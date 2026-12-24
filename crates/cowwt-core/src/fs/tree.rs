//! 目录树级别的扫描与克隆。

use super::{clone_dir_native, clone_file, copy_file, make_link, pool, remove_any, set_mtime};
use rayon::prelude::*;
use std::io;
use std::path::{Path, PathBuf};

/// 目录树清单，路径均相对扫描根；`dirs` 保证父目录在前。
#[derive(Debug, Default)]
pub struct TreeScan {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub links: Vec<(PathBuf, PathBuf)>,
    /// 被排除规则命中的条目，以及 socket / FIFO 等特殊文件。
    pub skipped: Vec<PathBuf>,
    /// `skipped` 中是否含有目录。
    pub skipped_dir: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TreeStats {
    pub files: u64,
}

impl TreeScan {
    fn absorb(mut self, other: Self) -> Self {
        self.dirs.extend(other.dirs);
        self.files.extend(other.files);
        self.links.extend(other.links);
        self.skipped.extend(other.skipped);
        self.skipped_dir |= other.skipped_dir;
        self
    }
}

/// 源目录可能正在被其他进程修改，途中消失的条目直接忽略。
fn ignore_missing(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// 并行扫描 `root`。`skip` 接收相对路径，返回 true 表示排除（目录则整棵排除）。
pub fn scan_tree(root: &Path, skip: &(dyn Fn(&Path) -> bool + Sync)) -> io::Result<TreeScan> {
    pool().install(|| scan_dir(root, Path::new(""), skip))
}

fn scan_dir(
    root: &Path,
    rel: &Path,
    skip: &(dyn Fn(&Path) -> bool + Sync),
) -> io::Result<TreeScan> {
    let mut out = TreeScan::default();
    let mut subdirs = Vec::new();
    let entries = match std::fs::read_dir(root.join(rel)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !rel.as_os_str().is_empty() => {
            return Ok(out)
        }
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let child = rel.join(entry.file_name());
        let ft = entry.file_type()?;
        if skip(&child) {
            out.skipped_dir |= ft.is_dir();
            out.skipped.push(child);
        } else if ft.is_symlink() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                out.links.push((child, target));
            }
        } else if ft.is_dir() {
            subdirs.push(child);
        } else if ft.is_file() {
            out.files.push(child);
        } else {
            out.skipped.push(child);
        }
    }
    let nested = subdirs
        .into_par_iter()
        .map(|dir| {
            let mut scan = TreeScan::default();
            scan.dirs.push(dir.clone());
            Ok(scan.absorb(scan_dir(root, &dir, skip)?))
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(nested.into_iter().fold(out, TreeScan::absorb))
}

/// 以写时复制方式克隆整棵目录树。`dst` 必须不存在；失败时清理残留。
pub fn clone_tree(src: &Path, dst: &Path, scan: &TreeScan) -> io::Result<TreeStats> {
    let result = clone_tree_inner(src, dst, scan);
    if result.is_err() {
        let _ = remove_any(dst);
    }
    result
}

fn clone_tree_inner(src: &Path, dst: &Path, scan: &TreeScan) -> io::Result<TreeStats> {
    // 被排除的目录可能很大（例如嵌套的 worktree），此时逐项克隆，不先复制再删除。
    if !scan.skipped_dir {
        if let Some(result) = clone_dir_native(src, dst) {
            result?;
            for rel in &scan.skipped {
                remove_any(&dst.join(rel))?;
            }
            return Ok(stats(scan));
        }
    }
    materialize(src, dst, scan, clone_file)
}

/// 普通字节拷贝整棵目录树，仅用于用户显式要求的场景。
pub fn copy_tree(src: &Path, dst: &Path, scan: &TreeScan) -> io::Result<TreeStats> {
    let result = materialize(src, dst, scan, copy_file);
    if result.is_err() {
        let _ = remove_any(dst);
    }
    result
}

fn stats(scan: &TreeScan) -> TreeStats {
    TreeStats {
        files: (scan.files.len() + scan.links.len()) as u64,
    }
}

fn materialize(
    src: &Path,
    dst: &Path,
    scan: &TreeScan,
    place: fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<TreeStats> {
    std::fs::create_dir(dst)?;
    for rel in &scan.dirs {
        std::fs::create_dir(dst.join(rel))?;
    }
    pool().install(|| {
        scan.files.par_iter().try_for_each(|rel| {
            if crate::interrupt::requested() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            ignore_missing(place(&src.join(rel), &dst.join(rel)))
        })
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
    Ok(stats(scan))
}

pub(crate) fn copy_dir_attrs(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(src)?;
    set_mtime(dst, meta.modified()?)?;
    #[cfg(unix)]
    std::fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}
