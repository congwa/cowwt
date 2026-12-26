//! 保留区：`.git/cowwt/recovered/<id>/`。存放无法判定能否删除的文件，cowwt 从不自动清空它。

use crate::fs::{copy_file, remove_any, rename_new, unique_sibling, write_atomic, Anchor};
use crate::git::Repo;
use anyhow::{bail, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const INFO: &str = "info.json";
const FILES: &str = "files";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    /// 文件原来所在的工作区，不经过任何链接。
    root: PathBuf,
    /// Unix 秒。
    kept_at: u64,
}

/// 一次操作留下的全部文件。
#[derive(Debug)]
pub struct Kept {
    pub id: String,
    /// 文件原来所在的工作区；记录读不出来时为 `None`，此时不能放回。
    pub root: Option<PathBuf>,
    pub kept_at: u64,
    /// 相对 `root` 的路径。
    pub files: Vec<PathBuf>,
    /// 没有权限读取的目录，其中的内容没有列在 `files` 里。
    pub unreadable: Vec<PathBuf>,
}

/// 保留区所在位置。
pub fn base(repo: &Repo) -> PathBuf {
    repo.state_dir().join("recovered")
}

/// 改名；跨卷时改为拷贝后删除。目标已存在时失败。
fn relocate(from: &Path, to: &Path) -> io::Result<()> {
    match rename_new(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let meta = from.symlink_metadata()?;
            if meta.is_dir() {
                std::fs::create_dir(to)?;
                for entry in std::fs::read_dir(from)? {
                    let entry = entry?;
                    relocate(&entry.path(), &to.join(entry.file_name()))?;
                }
                return std::fs::remove_dir(from);
            }
            if to.symlink_metadata().is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            copy_file(from, to)?;
            std::fs::remove_file(from)
        }
        other => other,
    }
}

/// 把 `file`（原位置是 `root/rel`）移入保留区，返回新位置。
pub fn keep(repo: &Repo, id: &str, root: &Path, rel: &Path, file: &Path) -> Result<PathBuf> {
    let dir = base(repo).join(id);
    let info = dir.join(INFO);
    if !info.exists() {
        let kept_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let root = root.to_path_buf();
        write_atomic(&info, &serde_json::to_vec_pretty(&Info { root, kept_at })?)?;
    }
    let mut to = dir.join(FILES);
    if !rel.as_os_str().is_empty() {
        to = to.join(rel);
    }
    std::fs::create_dir_all(to.parent().unwrap_or(&dir))?;
    if to.symlink_metadata().is_ok() {
        to = unique_sibling(&to);
    }
    relocate(file, &to).with_context(|| tr!("无法保留 {}", "cannot keep {}", file.display()))?;
    Ok(to)
}

/// 列出 `dir/rel` 下的文件；读不全的目录记入 `unreadable`。
fn walk(dir: &Path, rel: &Path, files: &mut Vec<PathBuf>, unreadable: &mut Vec<PathBuf>) {
    let mut visit = || -> io::Result<()> {
        for entry in std::fs::read_dir(dir.join(rel))? {
            let entry = entry?;
            let child = rel.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                walk(dir, &child, files, unreadable);
            } else {
                files.push(child);
            }
        }
        Ok(())
    };
    // 不存在说明上次已经放回，只差删除登记。
    if visit().is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
        unreadable.push(rel.to_path_buf());
    }
}

/// 自下而上删除空目录。里面还有任何东西时返回错误，什么内容都不会丢。
fn remove_empty(dir: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty(&entry.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

/// 保留区存在却读不到时返回错误，不能当作没有内容。
pub fn list(repo: &Repo) -> Result<Vec<Kept>> {
    let mut out = Vec::new();
    let home = base(repo);
    let read = |e| {
        Err::<Vec<Kept>, io::Error>(e)
            .with_context(|| tr!("无法读取 {}", "cannot read {}", home.display()))
    };
    let entries = match std::fs::read_dir(&home) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return read(e),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return read(e),
        };
        let info = std::fs::read(entry.path().join(INFO))
            .ok()
            .and_then(|b| serde_json::from_slice::<Info>(&b).ok());
        let (mut files, mut unreadable) = (Vec::new(), Vec::new());
        walk(
            &entry.path().join(FILES),
            Path::new(""),
            &mut files,
            &mut unreadable,
        );
        files.sort();
        out.push(Kept {
            id: entry.file_name().to_string_lossy().into_owned(),
            // 相对路径会让文件落进当前目录，与读不出来一样处理。
            root: info
                .as_ref()
                .map(|i| i.root.clone())
                .filter(|r| r.is_absolute()),
            kept_at: info.map_or(0, |i| i.kept_at),
            files,
            unreadable,
        });
    }
    out.sort_by(|a, b| (a.kept_at, &a.id).cmp(&(b.kept_at, &b.id)));
    Ok(out)
}

fn find(repo: &Repo, id: &str) -> Result<Kept> {
    match list(repo)?.into_iter().find(|k| k.id == id) {
        Some(kept) => Ok(kept),
        None => bail!(tr!("没有编号为 {id} 的内容", "nothing is kept under {id}")),
    }
}

/// 名字已被占用时依次改用的名字。
fn names<'a>(name: &'a OsStr, id: &'a str) -> impl Iterator<Item = OsString> + 'a {
    let with = move |suffix: String| {
        let mut out = name.to_owned();
        out.push(suffix);
        out
    };
    std::iter::once(name.to_owned())
        .chain(std::iter::once(with(format!(".recovered-{id}"))))
        .chain((2..100).map(move |n| with(format!(".recovered-{id}-{n}"))))
}

/// 打开 `rel` 的上级目录，不存在时建立。途中遇到链接或文件时不穿过去，改用旁边的目录。
fn parent_of(root: &Anchor, rel: &Path, id: &str) -> io::Result<Option<Anchor>> {
    let mut held: Option<Anchor> = None;
    for part in rel.parent().into_iter().flat_map(Path::iter) {
        let at = held.as_ref().unwrap_or(root);
        let mut next = Err(io::ErrorKind::AlreadyExists.into());
        for name in names(part, id) {
            next = at.child(&name, true);
            if next.is_ok() || !at.contains(&name) {
                break;
            }
        }
        held = Some(next?);
    }
    Ok(held)
}

/// `path` 从根目录开始的第一个链接，包括 `path` 自己。
fn first_link(path: &Path) -> io::Result<Option<&Path>> {
    let mut all: Vec<&Path> = path.ancestors().collect();
    all.reverse();
    for at in all {
        match at.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(Some(at)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// 打开原来的工作区目录，不存在时建立。记录的位置不经过链接，现在途中出现了链接，说明上级
/// 目录已被换掉，穿过去就会放到别处。
fn open_root(root: &Path) -> Result<Anchor> {
    let direct = || {
        if let Some(link) = first_link(root)? {
            bail!(tr!(
                "{} 现在是一个链接，不能确定这些文件是否仍属于它指向的位置",
                "{} is a link now, so these files may not belong where it points",
                link.display()
            ));
        }
        Ok(())
    };
    direct()?;
    let mut missing = Vec::new();
    let mut at = root;
    while !super::exists(at)? {
        missing.push(at.file_name().context("no such directory")?);
        at = at.parent().context("no such directory")?;
    }
    let mut held = Anchor::open(at)?;
    let real = |held: &Anchor| -> Result<()> {
        // 核对与打开之间也可能换掉。
        direct()?;
        anyhow::ensure!(
            held.in_place(),
            pick("上级目录刚刚被换掉", "a parent directory was just replaced")
        );
        Ok(())
    };
    real(&held)?;
    // 缺少的部分逐级建立在已经打开的目录里。
    for name in missing.into_iter().rev() {
        held = held.child(name, true)?;
    }
    real(&held)?;
    Ok(held)
}

/// 把 `from` 放到 `root` 的 `rel`，不覆盖任何东西，返回最终位置。
fn put(root: &Anchor, from: &Path, rel: &Path, id: &str) -> io::Result<PathBuf> {
    let held = parent_of(root, rel, id)?;
    let at = held.as_ref().unwrap_or(root);
    let mut result = Err(io::ErrorKind::AlreadyExists.into());
    for name in names(rel.file_name().unwrap_or_default(), id) {
        let to = at.path().join(&name);
        result = match at.receive(from, &name) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => relocate(from, &to),
            other => other,
        }
        .map(|()| to);
        if result.is_ok() || !at.contains(&name) {
            break;
        }
    }
    result
}

/// 放回原位置，返回每个文件的最终位置。原位置已有文件时放在它旁边，绝不覆盖。
/// 有目录读不到时一个文件都不动，修好权限后可以再次执行。
pub fn restore(repo: &Repo, id: &str) -> Result<Vec<PathBuf>> {
    let _active = super::enter(repo)?;
    let kept = find(repo, id)?;
    let dir = base(repo).join(id);
    if let Some(rel) = kept.unreadable.first() {
        let at = dir.join(FILES).join(rel);
        bail!(tr!(
            "无法读取 {}，没有放回任何文件；修正权限后再试",
            "cannot read {}, so nothing was restored; fix its permissions and try again",
            at.display()
        ));
    }
    let root = kept.root.with_context(|| {
        tr!(
            "无法从 {} 得知这些文件原来的位置，没有放回任何文件；修正它之后再试，或直接从 {} 中取回",
            "cannot tell from {} where these files belong, so nothing was restored; fix it and try again, or take them from {}",
            dir.join(INFO).display(),
            dir.join(FILES).display()
        )
    })?;
    let mut out = Vec::new();
    let target = open_root(&root).with_context(|| {
        tr!(
            "没有放回任何文件，它们仍保留在 {}",
            "nothing was restored; the files are still in {}",
            dir.join(FILES).display()
        )
    })?;
    for rel in &kept.files {
        let to = put(&target, &dir.join(FILES).join(rel), rel, id)
            .with_context(|| tr!("无法放回 {}", "cannot restore {}", root.join(rel).display()))?;
        out.push(to);
    }
    // 文件都已移走，剩下的只应是空目录；出现别的东西就原样留着。
    remove_empty(&dir.join(FILES))
        .and_then(|()| std::fs::remove_file(dir.join(INFO)))
        .and_then(|()| std::fs::remove_dir(&dir))
        .with_context(|| {
            tr!(
                "文件已放回，但 {} 中还有内容，没有删除",
                "the files were restored, but {} still has content and was not deleted",
                dir.display()
            )
        })?;
    Ok(out)
}

/// 永久删除。调用方必须已经得到用户确认。
pub fn discard(repo: &Repo, id: &str) -> Result<()> {
    let _active = super::enter(repo)?;
    let kept = find(repo, id)?;
    Ok(remove_any(&base(repo).join(kept.id))?)
}
