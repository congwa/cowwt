//! 把准备好的内容装入打开着的目录：只改名，从不覆盖，也不依赖目录此刻的路径。

use super::Installed;
use crate::fs::{Anchor, FileId};
use crate::git::tracked::digest;
use anyhow::{Context, Result};
use cowwt_git_shim::tr;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// [`merge`] 的结果，路径均相对目标目录。
#[derive(Default)]
pub struct Merged {
    /// 单独改名装入的文件与链接，以及装入之前的身份与内容摘要：改名会更新它们的 ctime。
    pub renamed: HashMap<PathBuf, (FileId, u128)>,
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

/// 把目录 `staged` 的内容装入 `root`；同名目录已经存在时逐层合并。
pub fn merge(root: &Anchor, staged: &Path) -> Result<Merged> {
    let mut out = Merged::default();
    descend(root, staged, Path::new(""), &mut out)?;
    out.occupied.sort();
    Ok(out)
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
