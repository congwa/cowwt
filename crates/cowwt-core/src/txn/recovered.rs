//! 保留区：`.git/cowwt/recovered/<id>/`。存放无法判定能否删除的文件，cowwt 从不自动清空它。

use crate::fs::{copy_file, remove_any, rename_new, unique_sibling, write_atomic};
use crate::git::Repo;
use anyhow::{bail, Context, Result};
use cowwt_git_shim::tr;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const INFO: &str = "info.json";
const FILES: &str = "files";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    /// 文件原来所在的工作区。
    root: PathBuf,
    /// Unix 秒。
    kept_at: u64,
}

/// 一次操作留下的全部文件。
#[derive(Debug)]
pub struct Kept {
    pub id: String,
    pub root: PathBuf,
    pub kept_at: u64,
    /// 相对 `root` 的路径。
    pub files: Vec<PathBuf>,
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

fn walk(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir.join(rel))
        .into_iter()
        .flatten()
        .flatten()
    {
        let child = rel.join(entry.file_name());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(dir, &child, out);
        } else {
            out.push(child);
        }
    }
}

pub fn list(repo: &Repo) -> Vec<Kept> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(base(repo))
        .into_iter()
        .flatten()
        .flatten()
    {
        let info = std::fs::read(entry.path().join(INFO))
            .ok()
            .and_then(|b| serde_json::from_slice::<Info>(&b).ok());
        let mut files = Vec::new();
        walk(&entry.path().join(FILES), Path::new(""), &mut files);
        files.sort();
        out.push(Kept {
            id: entry.file_name().to_string_lossy().into_owned(),
            root: info.as_ref().map(|i| i.root.clone()).unwrap_or_default(),
            kept_at: info.map_or(0, |i| i.kept_at),
            files,
        });
    }
    out.sort_by(|a, b| (a.kept_at, &a.id).cmp(&(b.kept_at, &b.id)));
    out
}

fn find(repo: &Repo, id: &str) -> Result<Kept> {
    match list(repo).into_iter().find(|k| k.id == id) {
        Some(kept) => Ok(kept),
        None => bail!(tr!("没有编号为 {id} 的内容", "nothing is kept under {id}")),
    }
}

/// 放回原位置，返回每个文件的最终位置。原位置已有文件时放在它旁边，绝不覆盖。
pub fn restore(repo: &Repo, id: &str) -> Result<Vec<PathBuf>> {
    let kept = find(repo, id)?;
    let dir = base(repo).join(id);
    let mut out = Vec::new();
    for rel in &kept.files {
        let from = dir.join(FILES).join(rel);
        let mut to = kept.root.join(rel);
        std::fs::create_dir_all(to.parent().unwrap_or(&kept.root))?;
        if to.symlink_metadata().is_ok() {
            let name = to.file_name().unwrap_or_default().to_string_lossy();
            to = to.with_file_name(format!("{name}.recovered-{id}"));
        }
        relocate(&from, &to)
            .with_context(|| tr!("无法放回 {}", "cannot restore {}", to.display()))?;
        out.push(to);
    }
    remove_any(&dir)?;
    Ok(out)
}

/// 永久删除。调用方必须已经得到用户确认。
pub fn discard(repo: &Repo, id: &str) -> Result<()> {
    let kept = find(repo, id)?;
    Ok(remove_any(&base(repo).join(kept.id))?)
}
