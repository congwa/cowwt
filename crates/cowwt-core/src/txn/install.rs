//! 把准备好的内容装入打开着的目录：只改名，从不覆盖，也不依赖目录此刻的路径。

use super::Installed;
use crate::fs::{Anchor, FileId};
use crate::git::index::{Entry, Index};
use crate::git::tracked::{digest, local_path};
use anyhow::{Context, Result};
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// [`merge`] 的结果，路径均相对目标目录。
#[derive(Default)]
pub struct Merged {
    /// 单独改名装入的文件与链接，以及装入之前的身份与内容摘要：改名会更新它们的 ctime。
    pub renamed: HashMap<PathBuf, (FileId, u128)>,
    /// 提前建立的上级目录。
    pub made: HashSet<PathBuf>,
    /// 位置上已有别人的内容，没有装入。
    pub occupied: Vec<PathBuf>,
}

/// 装入一项。已被占用时返回 [`Installed::Occupied`]。
fn put(at: &Anchor, staged: &Path, name: &OsStr) -> Result<Installed> {
    match at.receive(staged, name) {
        Ok(()) => Ok(Installed::Yes),
        Err(_) if at.contains(name) => Ok(Installed::Occupied),
        Err(e) => Err(e).with_context(|| {
            tr!(
                "无法写入 {}",
                "cannot write {}",
                at.path().join(name).display()
            )
        }),
    }
}

/// 把 `staged` 整个装到目标目录的 `rel`，上级目录不存在时建立。
pub fn install_at(root: &Anchor, staged: &Path, rel: &Path) -> Result<Installed> {
    let name = rel.file_name().context("empty path")?;
    let mut held: Option<Anchor> = None;
    for part in rel.parent().into_iter().flat_map(Path::iter) {
        let at = held.as_ref().unwrap_or(root);
        let next = match at.child(part, true) {
            Ok(next) => next,
            // 别人在这里放了链接或文件，不能穿过去写。
            Err(_) if at.contains(part) => return Ok(Installed::Occupied),
            Err(e) => return Err(e.into()),
        };
        held = Some(next);
    }
    put(held.as_ref().unwrap_or(root), staged, name)
}

/// 把目录 `staged` 剩余的内容装入 `root`；同名目录已经存在时逐层合并。
pub fn merge(root: &Anchor, staged: &Path, out: &mut Merged) -> Result<()> {
    descend(root, staged, Path::new(""), out)?;
    out.occupied.sort();
    Ok(())
}

/// 只装入 `index` 中第 `range` 个文件，其余的留在 `staged`。整个目录都在范围内时一次改名。
///
/// 位置被占用的同样留下，由最后的 [`merge`] 报告。
pub fn place(
    root: &Anchor,
    staged: &Path,
    index: &Index,
    range: Range<usize>,
    out: &mut Merged,
) -> Result<()> {
    let entries = &index.entries;
    let mut at = range.start;
    while at < range.end {
        let path = &entries[at].path;
        let (mut len, mut next) = (path.len(), at + 1);
        for slash in (0..path.len()).filter(|&i| path[i] == b'/') {
            let inside = |e: &Entry| e.path.starts_with(&path[..=slash]);
            // 排在前面的已经处理过，目录不再完整。
            if at > 0 && inside(&entries[at - 1]) {
                continue;
            }
            // 同一目录里的文件在索引中总是相邻的。
            let end = at + entries[at..].partition_point(inside);
            if end <= range.end {
                (len, next) = (slash, end);
                break;
            }
        }
        place_one(root, staged, &local_path(&path[..len]), out)?;
        at = next;
    }
    Ok(())
}

/// 建立 `rel` 的各级上级目录。途中遇到别人的链接或文件时停下，装入时自会报告。
pub fn make_parents(root: &Anchor, rel: &Path, out: &mut Merged) -> Result<()> {
    let mut held: Option<Anchor> = None;
    let mut path = PathBuf::new();
    for part in rel.parent().into_iter().flat_map(Path::iter) {
        let at = held.as_ref().unwrap_or(root);
        path.push(part);
        if !at.contains(part) {
            out.made.insert(path.clone());
        }
        let next = match at.child(part, true) {
            Err(_) if at.contains(part) => return Ok(()),
            other => other?,
        };
        held = Some(next);
    }
    Ok(())
}

fn place_one(root: &Anchor, staged: &Path, rel: &Path, out: &mut Merged) -> Result<()> {
    let from = staged.join(rel);
    let is_dir = match from.symlink_metadata() {
        Ok(meta) => meta.is_dir(),
        // 稀疏检出时没有写出。
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let before = if is_dir {
        None
    } else {
        Some((FileId::read(&from)?, digest(&from)?))
    };
    if install_at(root, &from, rel)? == Installed::Yes {
        if let Some(before) = before {
            out.renamed.insert(rel.to_path_buf(), before);
        }
        return Ok(());
    }
    if !is_dir {
        return Ok(());
    }
    // 别人先建立了同名目录。
    let mut held: Option<Anchor> = None;
    for part in rel {
        match held.as_ref().unwrap_or(root).child(part, false) {
            Ok(next) => held = Some(next),
            Err(_) => return Ok(()),
        }
    }
    let known = out.occupied.len();
    descend(held.as_ref().unwrap_or(root), &from, rel, out)?;
    out.occupied.truncate(known);
    Ok(())
}

fn descend(at: &Anchor, staged: &Path, rel: &Path, out: &mut Merged) -> Result<()> {
    for entry in std::fs::read_dir(staged)? {
        let entry = entry?;
        let (from, name) = (entry.path(), entry.file_name());
        let rel = rel.join(&name);
        // 指向登记信息的指针，目标里已经有了。
        if rel == Path::new(".git") {
            continue;
        }
        let is_dir = entry.file_type()?.is_dir();
        let before = if is_dir {
            None
        } else {
            Some((FileId::read(&from)?, digest(&from)?))
        };
        if put(at, &from, &name)? == Installed::Yes {
            if let Some(before) = before {
                out.renamed.insert(rel, before);
            }
            continue;
        }
        match at.child(&name, false) {
            Ok(child) if is_dir => descend(&child, &from, &rel, out)?,
            _ => out.occupied.push(rel),
        }
    }
    Ok(())
}
