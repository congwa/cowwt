//! 只补齐缓存：用于已经由原生 git 检出好的工作区（post-checkout 兜底、编辑器的初始化脚本）。

use super::add::{config_root, mark_filled};
use super::populate::{place_caches, CacheJob, CacheReport, Placement};
use crate::config::{Config, Fallback, Mode};
use crate::fs::canonical;
use crate::git::baseline::Baseline;
use crate::git::donor::{self, cache_score, Donor};
use crate::git::tracked::{self, DonorScan};
use crate::git::{Git, Repo};
use anyhow::Result;
use std::path::{Path, PathBuf};

pub fn worktree_roots(repo: &Repo) -> Vec<PathBuf> {
    repo.worktrees()
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.root)
        .collect()
}

/// 给已存在的 linked worktree 带入缓存。主工作区不处理。
pub fn run(git: &Git, worktree: &Path) -> Result<CacheReport> {
    let repo = Repo::at(git, worktree)?;
    let cfg = Config::load(config_root(&repo).as_deref());
    let dst = canonical(worktree);
    let is_main = repo.main_root().is_some_and(|main| canonical(&main) == dst);
    if !cfg.enabled || cfg.mode == Mode::Strict || is_main {
        return Ok(CacheReport::default());
    }
    let Some(head) = repo_head(&repo, &dst) else {
        return Ok(CacheReport::default());
    };
    let selected = donor::select(&repo, &head, &dst, &cfg, true, &[]);
    let (donor, scan, can_clone) = match &selected {
        Some(sel) => {
            let scan = tracked::scan(git, &sel.donor, repo.hash, &sel.changed, &repo.state_dir())?;
            (sel.donor.clone(), scan, true)
        }
        None => match fallback_source(&repo, &cfg, &dst)? {
            Some((donor, scan)) => (donor, scan, false),
            None => return Ok(CacheReport::default()),
        },
    };
    let worktrees = worktree_roots(&repo);
    let job = CacheJob {
        src: &donor.root,
        dst: &dst,
        unknown: scan.unknown(),
        worktrees: &worktrees,
        placement: Placement::choose(&cfg, &donor, &repo, can_clone),
    };
    let report = place_caches(&job, &cfg, &mut git.at(&dst))?;
    mark_filled(&dst);
    Ok(report)
}

fn repo_head(repo: &Repo, dst: &Path) -> Option<String> {
    crate::git::cmd::capture_text(
        repo.git
            .at(dst)
            .args(["rev-parse", "-q", "--verify", "HEAD"]),
    )
    .ok()
}

/// 没有可共享存储的源时，仍可从缓存最多的工作区拷贝小文件，或叠加基线。
pub fn fallback_source(
    repo: &Repo,
    cfg: &Config,
    dst: &Path,
) -> Result<Option<(Donor, DonorScan)>> {
    if cfg.fallback == Fallback::ReflinkOnly {
        return Ok(None);
    }
    let baseline = (cfg.fallback == Fallback::Overlay)
        .then(|| Baseline::current(repo))
        .flatten()
        .map(|b| Donor::from_baseline(repo, &b));
    let donor = baseline.or_else(|| {
        repo.worktrees()
            .ok()?
            .iter()
            .filter_map(Donor::from_worktree)
            .filter(|d| canonical(&d.root) != dst)
            .map(|d| (cache_score(&d.root, cfg), d))
            .filter(|(score, _)| *score > 0)
            // 分数相同时取靠前的，即主工作区优先。
            .reduce(|a, b| if b.0 > a.0 { b } else { a })
            .map(|(_, d)| d)
    });
    let Some(donor) = donor else {
        return Ok(None);
    };
    let scan = tracked::scan(&repo.git, &donor, repo.hash, &[], &repo.state_dir())?;
    Ok(Some((donor, scan)))
}
