//! 只补齐缓存：用于已经由原生 git 检出好的工作区（post-checkout 兜底、编辑器的初始化脚本）。

use super::add::{config_root, mark_filled};
use super::populate::{install_caches, prepare_caches, sources, CacheJob, CacheReport};
use crate::config::{Config, Mode};
use crate::fs::{canonical, installs_exclusively, Anchor};
use crate::git::repo::resolve_git_dir;
use crate::git::{donor, tracked, Git, Repo, Worktree};
use crate::sched::{self, quota};
use crate::txn::{self, Txn};
use crate::{interrupt, ui};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use std::path::{Path, PathBuf};

pub fn worktree_roots(trees: &[Worktree]) -> Vec<PathBuf> {
    trees.iter().map(|w| w.root.clone()).collect()
}

/// 给已存在的 linked worktree 带入缓存。主工作区不处理。
/// `here` 是用户创建它时所在的目录，不清楚时为 `None`。
pub fn run(git: &Git, worktree: &Path, here: Option<&Path>) -> Result<CacheReport> {
    let mut report = CacheReport::default();
    let repo = Repo::at(git, worktree)?;
    let cfg = Config::load(config_root(&repo).as_deref());
    if !cfg.enabled || cfg.mode == Mode::Strict {
        return Ok(report);
    }
    let dst = canonical(worktree);
    // 这样的卷上无法不覆盖地装入缓存。
    if !installs_exclusively(&dst) || !installs_exclusively(&repo.common_dir) {
        return Ok(report);
    }
    // 之后只认这个目录与它的登记，不再按路径重新查找。
    let target = Anchor::open(&dst)?;
    let git_dir = canonical(&resolve_git_dir(&dst).context("no .git in the worktree")?);
    let trees = repo.worktrees()?;
    let is_main = |i: usize| i == 0 && !trees[0].bare;
    let Some(head) = trees
        .iter()
        .enumerate()
        .find(|(i, w)| !is_main(*i) && canonical(&w.root) == dst)
        .and_then(|(_, w)| w.head.clone())
    else {
        return Ok(report);
    };
    sched::set_jobs(cfg.jobs);
    sched::set_eager(true);
    let _foreground = quota::foreground();
    let _active = txn::enter(&repo)?;
    txn::tidy(&repo);

    let mut selected = donor::select(&repo, &trees, &head, &dst, &cfg, true);
    let scan = selected
        .as_ref()
        .map(|sel| tracked::scan_readable(git, &sel.donor, repo.hash, None, &repo.state_dir()))
        .transpose()?;
    let from = selected.as_ref().zip(scan.as_ref());
    let from = from.map(|(sel, scan)| (&sel.donor, scan.unknown()));
    let (dirs, local) = sources(&repo, &trees, &cfg, &dst, here, from)?;
    let txn = Txn::beside(&repo, &dst)?;
    // 工作区已经由 git 检出好，缓存带到一半被终止也不影响使用。
    txn.mark_usable()?;
    let job = CacheJob {
        repo: &repo,
        cfg: &cfg,
        dst: &dst,
        present: &dst,
        worktrees: &worktree_roots(&trees),
        dirs,
        local,
        missed: Default::default(),
    };
    let ask = || git.detached(&git_dir, &dst, &git_dir.join("index"));
    // 目录没变时，里面的 `.git` 也可能已经换成另一个仓库。
    let intact =
        || target.in_place() && resolve_git_dir(&dst).is_some_and(|d| canonical(&d) == git_dir);
    let ready = prepare_caches(&job, txn.stage(), &ask)?;
    // 来源工作区里的内容已经克隆完，不让移除它的命令多等。
    if let Some(sel) = &mut selected {
        sel.finished_reading();
    }
    interrupt::check()?;
    let complete = install_caches(
        &job,
        ready,
        &git_dir,
        &git_dir.join("index"),
        &target,
        &intact,
        &ask,
        &mut report,
    )?;
    txn.finish();
    if complete {
        mark_filled(&git_dir);
    } else {
        ui::warn(pick(
            "工作区在此期间被移走，没有带入其余缓存",
            "the worktree was moved in the meantime, so the remaining caches were not brought along",
        ));
    }
    Ok(report)
}
