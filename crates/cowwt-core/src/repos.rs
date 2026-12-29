//! 拥有 cowwt 状态的仓库名册，供卸载时逐一清理。

use crate::fs::write_atomic;
use crate::git::{Git, Repo};
use crate::lock::{Attempt, FileLock, Patience, Share};
use crate::ops::overlay::release;
use crate::txn;
use anyhow::{bail, ensure, Result};
use cowwt_git_shim::lang::pick;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 登记只需几毫秒。
const WAIT: Duration = Duration::from_secs(1);

/// 登记拥有 cowwt 状态的仓库，供卸载时逐一清理。
pub fn register_repo(repo: &Repo) -> Result<()> {
    let file = registry_file();
    let is_known = |all: &[PathBuf]| all.contains(&repo.common_dir);
    if is_known(&registered_repos()) {
        return Ok(());
    }
    // 名册由全部仓库共用。别处占着不放时不等它，下一次命令会再登记。
    let lock = file.with_extension("lock");
    let _guard = match FileLock::lock(&lock, Share::Exclusive, Patience::UpTo(WAIT)) {
        Attempt::Taken(lock) => lock,
        Attempt::Busy => bail!(pick("仓库名册正被占用", "the list of repositories is busy")),
        Attempt::Unopenable(e) => return Err(e.into()),
    };
    let mut all = registered_repos();
    if !is_known(&all) {
        all.push(repo.common_dir.clone());
        write_atomic(&file, &serde_json::to_vec_pretty(&all)?)?;
    }
    Ok(())
}

pub fn registered_repos() -> Vec<PathBuf> {
    std::fs::read(registry_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn registry_file() -> PathBuf {
    crate::config::home().join("repos.json")
}

/// 移除某个仓库里的 cowwt 状态，保留区除外。只动 `.git/cowwt`，不碰任何 worktree。
/// 有操作正在进行或没能收尾时返回错误，什么都不删。
pub fn purge_state(git: &Git, common_dir: &Path) -> Result<()> {
    let repo = Repo::at(git, common_dir)?;
    ensure!(
        repo.common_dir == common_dir,
        pick("仓库位置已变化", "the repository has moved")
    );
    txn::purge(&repo, || release(&repo, |_| true).map(drop))
}
