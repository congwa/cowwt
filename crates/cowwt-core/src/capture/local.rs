//! `.env` 这类单个文件。它们代表环境而不是构建产物，取自固定的工作区，不属于那份副本。

use super::candidates;
use super::source::{self, Unknown};
use crate::config::{Config, Fallback, LocalFrom};
use crate::facts::Donor;
use crate::fs::{self, canonical, FileId, Kind};
use crate::git::{Repo, Worktree};
use crate::relocate::Move;
use crate::txn;
use crate::ui::{self, Cause};
use anyhow::{ensure, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::{Path, PathBuf};

/// 没有写时复制能力时，允许直接拷贝的单个配置文件大小上限。
const MAX_PLAIN_COPY: u64 = 1 << 20;
/// 文件在克隆期间发生变化时，总共尝试的次数。
const ATTEMPTS: usize = 2;

/// 备好的单个文件。
pub(crate) struct Local {
    pub rel: PathBuf,
    pub at: PathBuf,
}

/// 取自哪个工作区；没有合适的来源时不带入。
///
/// `here` 是用户执行命令时所在的目录，不清楚时为 `None`。
pub(crate) fn root(
    trees: &[Worktree],
    cfg: &Config,
    dst: &Path,
    here: Option<&Path>,
) -> Option<PathBuf> {
    let dst = canonical(dst);
    let usable = |w: &&Worktree| !w.bare && canonical(&w.root) != dst;
    let main = trees.first().filter(usable).map(|w| w.root.clone());
    let current = || {
        let here = canonical(here?);
        trees
            .iter()
            .filter(usable)
            .filter(|w| here.starts_with(canonical(&w.root)))
            .max_by_key(|w| w.root.as_os_str().len())
            .map(|w| w.root.clone())
    };
    match cfg.local_from {
        LocalFrom::Main => main.or_else(current),
        LocalFrom::Current => current().or_else(|| {
            let main = main?;
            ui::warn(&tr!(
                "无法确定命令在哪个工作区执行，本地配置改为取自主工作区 {}",
                "could not tell which worktree the command ran in, so local config comes from the main worktree {}",
                main.display()
            ));
            Some(main)
        }),
    }
}

/// 列出 `root` 里不受跟踪的条目。
pub(crate) fn list(repo: &Repo, trees: &[Worktree], root: &Path) -> Result<Vec<Unknown>> {
    let donor = trees
        .iter()
        .find(|w| w.root == root)
        .and_then(Donor::from_worktree);
    let Some(donor) = donor else {
        return Ok(Vec::new());
    };
    let listed = source::list(&repo.git, &donor, repo.hash, None, &repo.state_dir())?;
    Ok(listed.partial().0.unknown().to_vec())
}

/// 把命中白名单的单个文件克隆到 `stage`。单项失败只影响该项。
pub(crate) fn take(
    cfg: &Config,
    root: &Path,
    unknown: &[Unknown],
    stage: &Path,
    dst: &Path,
) -> Vec<Local> {
    let files = candidates(root, unknown, cfg).into_iter();
    let mut out = Vec::new();
    for (n, item) in files.filter(|u| !u.is_dir).enumerate() {
        let at = stage.join(format!("local-{n}"));
        match one(cfg, root, &item.rel, &at, dst) {
            Ok(true) => out.push(Local { rel: item.rel, at }),
            Ok(false) => {}
            Err(e) => ui::explain(
                &item.rel.display().to_string(),
                &Cause::Failed(format!("{e:#}")),
            ),
        }
    }
    out
}

/// 按策略跳过时返回 `false`。
fn one(cfg: &Config, root: &Path, rel: &Path, staged: &Path, dst: &Path) -> Result<bool> {
    let src = root.join(rel);
    let mut steady = false;
    for _ in 0..ATTEMPTS {
        let before = FileId::read(&src)?;
        match before.kind {
            Kind::File { .. } => {
                if fs::clone_file(&src, staged).is_err() {
                    txn::discard_staged(staged, Path::new(""))?;
                    if cfg.fallback == Fallback::ReflinkOnly || before.size > MAX_PLAIN_COPY {
                        return Ok(false);
                    }
                    fs::copy_file(&src, staged)?;
                }
            }
            Kind::Symlink => {
                let target = std::fs::read_link(&src)?;
                let mut mv = Move::new(root, dst);
                mv.learn([target.as_os_str().as_encoded_bytes()]);
                fs::make_link(&src, &mv.relink(rel, &target).unwrap_or(target), staged)?;
            }
            _ => return Ok(false),
        }
        steady = FileId::read(&src)? == before;
        if steady {
            break;
        }
        txn::discard_staged(staged, Path::new(""))?;
    }
    ensure!(
        steady,
        pick(
            "文件正在被其他程序修改",
            "another program is modifying the file"
        )
    );
    Ok(true)
}
