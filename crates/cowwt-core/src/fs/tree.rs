//! 目录树级别的扫描与克隆。

use super::{
    bulk, clone_dir_native, clone_file, copy_file, is_locked, make_link, remove_any, set_mtime,
    unlock, FileId, Kind,
};
use crate::sched::{self, Channel};
use anyhow::Result;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// 目录树清单，路径均相对扫描根；`dirs` 保证父目录在前。
#[derive(Debug, Default)]
pub struct TreeScan {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    /// 与 `files` 一一对应。
    pub ids: Vec<FileId>,
    /// 与 `files` 一一对应的数据流标识，见 [`bulk::Found::stream`]。
    pub streams: Vec<Option<u64>>,
    pub links: Vec<(PathBuf, PathBuf)>,
    /// 被排除规则命中的条目，以及 socket / FIFO 等特殊文件。
    pub skipped: Vec<PathBuf>,
    /// `skipped` 中是否含有目录。
    pub skipped_dir: bool,
    /// 带有锁定标志的文件、目录与链接，见 [`is_locked`]。
    pub locked: Vec<PathBuf>,
    /// 读不了的目录与原因，其中的内容不在清单里。只有 [`scan_readable`] 会留下它们。
    pub unreadable: Vec<(PathBuf, io::Error)>,
}

impl TreeScan {
    fn absorb(&mut self, other: Self) {
        self.dirs.extend(other.dirs);
        self.files.extend(other.files);
        self.ids.extend(other.ids);
        self.streams.extend(other.streams);
        self.links.extend(other.links);
        self.skipped.extend(other.skipped);
        self.skipped_dir |= other.skipped_dir;
        self.locked.extend(other.locked);
        self.unreadable.extend(other.unreadable);
    }

    /// 去掉 `roots` 中各目录及其下的全部条目。
    pub fn without(&mut self, roots: &HashSet<PathBuf>) {
        let gone = |rel: &Path| roots.iter().any(|root| rel.starts_with(root));
        let keep: Vec<bool> = self.files.iter().map(|rel| !gone(rel)).collect();
        fn pick<T>(items: &mut Vec<T>, keep: &[bool]) {
            let mut at = keep.iter();
            items.retain(|_| *at.next().unwrap_or(&true));
        }
        pick(&mut self.files, &keep);
        pick(&mut self.ids, &keep);
        pick(&mut self.streams, &keep);
        self.dirs.retain(|rel| !gone(rel));
        self.links.retain(|(rel, _)| !gone(rel));
        self.skipped.retain(|rel| !gone(rel));
        self.locked.retain(|rel| !gone(rel));
    }

    /// 普通文件与链接的数量。
    pub fn count(&self) -> u64 {
        (self.files.len() + self.links.len()) as u64
    }
}

/// 源目录可能正在被其他进程修改，途中消失的条目直接忽略。
fn ignore_missing(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// 扫描 `root`。`skip` 接收相对路径，返回 true 表示排除（目录则整棵排除）。
/// 有目录读不了时整个失败：调用方要的是完整的清单。
pub fn scan_tree(root: &Path, skip: &(dyn Fn(&Path) -> bool + Sync)) -> Result<TreeScan> {
    scan(root, skip, false)
}

/// 同 [`scan_tree`]，但读不了的目录（没有权限、路径过长）只记入 [`TreeScan::unreadable`]，
/// 其余照常列出。用于只挑选文件、不需要完整清单的场合。
pub fn scan_readable(root: &Path, skip: &(dyn Fn(&Path) -> bool + Sync)) -> Result<TreeScan> {
    scan(root, skip, true)
}

fn scan(root: &Path, skip: &(dyn Fn(&Path) -> bool + Sync), lenient: bool) -> Result<TreeScan> {
    let parts = sched::walk(Channel::Read, vec![PathBuf::new()], |rel, more| {
        let mut out = TreeScan::default();
        let entries = match bulk::read_dir(&root.join(&rel)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !rel.as_os_str().is_empty() => {
                return Ok(out)
            }
            Err(e) if lenient => {
                out.unreadable.push((rel, e));
                return Ok(out);
            }
            other => other?,
        };
        for entry in entries {
            let child = rel.join(&entry.name);
            let is_dir = entry.id.kind == Kind::Dir;
            if skip(&child) {
                out.skipped_dir |= is_dir;
                out.skipped.push(child);
                continue;
            }
            if is_locked(&entry.id) {
                out.locked.push(child.clone());
            }
            match entry.id.kind {
                Kind::Symlink => {
                    if let Ok(target) = std::fs::read_link(root.join(&child)) {
                        out.links.push((child, target));
                    }
                }
                Kind::Dir => {
                    out.dirs.push(child.clone());
                    more.push(child);
                }
                Kind::File { .. } => {
                    out.files.push(child);
                    out.ids.push(entry.id);
                    out.streams.push(entry.stream);
                }
                Kind::Other => out.skipped.push(child),
            }
        }
        Ok(out)
    })?;
    let mut all = TreeScan::default();
    for part in parts {
        all.absorb(part);
    }
    // 按字节排序时，父目录是子目录的前缀，总在前面。
    all.dirs
        .sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    Ok(all)
}

/// 以写时复制方式克隆整棵目录树。`dst` 必须不存在，且位于暂存区：失败时残留由调用方丢弃。
pub fn clone_tree(src: &Path, dst: &Path, scan: &TreeScan) -> Result<()> {
    // 被排除的目录可能很大（例如嵌套的 worktree），此时逐项克隆，不先复制再删除。
    if !scan.skipped_dir {
        if let Some(result) = clone_dir_native(src, dst) {
            result?;
            // 先去掉标志：锁定的目录里删不了东西。
            unlock_clones(dst, scan)?;
            for rel in &scan.skipped {
                remove_any(&dst.join(rel))?;
            }
            return Ok(());
        }
    }
    materialize(src, dst, scan, Channel::Metadata, clone_file)?;
    unlock_clones(dst, scan)
}

/// 克隆会带上“已锁定”一类的标志，带着它们的文件、目录与链接以后改不了也删不掉，连同
/// 所在的工作区。副本是新的，不需要这种保护。
fn unlock_clones(dst: &Path, scan: &TreeScan) -> Result<()> {
    // 根目录本身不在清单里。
    for rel in scan
        .locked
        .iter()
        .map(PathBuf::as_path)
        .chain([Path::new("")])
    {
        ignore_missing(unlock(&dst.join(rel)))?;
    }
    Ok(())
}

/// 普通字节拷贝整棵目录树，仅用于用户显式要求的场景。对 `dst` 的要求同 [`clone_tree`]。
pub fn copy_tree(src: &Path, dst: &Path, scan: &TreeScan) -> Result<()> {
    materialize(src, dst, scan, Channel::Read, copy_file)?;
    // 系统的拷贝在能克隆时也会克隆。
    unlock_clones(dst, scan)
}

fn materialize(
    src: &Path,
    dst: &Path,
    scan: &TreeScan,
    channel: Channel,
    place: fn(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    std::fs::create_dir(dst)?;
    for rel in &scan.dirs {
        std::fs::create_dir(dst.join(rel))?;
    }
    sched::each(channel, scan.files.iter().collect(), |rel| {
        Ok(ignore_missing(place(&src.join(rel), &dst.join(rel)))?)
    })?;
    for (rel, target) in &scan.links {
        ignore_missing(make_link(&src.join(rel), target, &dst.join(rel)))?;
    }
    // 目录属性最后设置，且子目录先于父目录，避免只读目录挡住写入或 mtime 被改掉。
    for rel in scan
        .dirs
        .iter()
        .rev()
        .map(PathBuf::as_path)
        .chain([Path::new("")])
    {
        ignore_missing(copy_dir_attrs(&src.join(rel), &dst.join(rel)))?;
    }
    Ok(())
}

pub(crate) fn copy_dir_attrs(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(src)?;
    set_mtime(dst, meta.modified()?)?;
    #[cfg(unix)]
    std::fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}
