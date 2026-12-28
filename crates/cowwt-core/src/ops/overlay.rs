//! 叠加挂载：文件系统不能写时复制时，在 Linux 上共享热基线里的缓存。

use crate::fs::{overlay, unique_sibling};
use crate::git::Repo;
use crate::lock::FileLock;
use crate::txn;
use anyhow::Result;
use std::path::{Path, PathBuf};

fn overlay_lock(repo: &Repo) -> Result<FileLock> {
    Ok(FileLock::wait(&repo.state_dir().join("overlay.lock"))?)
}

/// 目标位置已经有别人的内容时返回 `false`。
pub(crate) fn mount_overlay(
    repo: &Repo,
    worktree: &Path,
    lower: &Path,
    target: &Path,
) -> Result<bool> {
    let state = repo.state_dir();
    let _guard = overlay_lock(repo)?;
    let layers = state.join("overlay");
    std::fs::create_dir_all(&layers)?;
    let mount = overlay::Mount {
        worktree: worktree.to_path_buf(),
        target: target.to_path_buf(),
        lower: lower.to_path_buf(),
        layer: unique_sibling(&layers.join("layer")),
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 由自己建立挂载点，已经存在就说明不是本次操作的。
    match std::fs::create_dir(target) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        other => other?,
    }
    mount.mount()?;
    let mut all = overlay::load(&state);
    all.push(mount);
    overlay::save(&state, &all)?;
    Ok(true)
}

/// 卸载并清理符合条件的叠加挂载。
pub fn release_overlays(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    if overlay::load(&repo.state_dir()).is_empty() {
        return Ok(0);
    }
    let _active = txn::enter(repo)?;
    release(repo, matches)
}

/// 调用方须阻止状态目录被清理。
pub(crate) fn release(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    let state = repo.state_dir();
    if overlay::load(&state).is_empty() {
        return Ok(0);
    }
    let _guard = overlay_lock(repo)?;
    let (gone, kept): (Vec<_>, Vec<_>) =
        overlay::load(&state).into_iter().partition(|m| matches(m));
    for mount in &gone {
        mount.unmount()?;
        txn::discard_state(repo, &mount.layer)?;
    }
    overlay::save(&state, &kept)?;
    Ok(gone.len())
}

/// 仍被挂载引用的下层目录。
pub fn overlays_in_use(repo: &Repo) -> Vec<PathBuf> {
    overlay::load(&repo.state_dir())
        .into_iter()
        .map(|m| m.lower)
        .collect()
}
