//! 热基线的建立与反哺。

use super::fill::worktree_roots;
use super::populate::{overlays_in_use, place_caches, register_repo, CacheJob, Placement};
use crate::config::{Config, Fallback};
use crate::fs::{canonical, remove_any, unique_sibling};
use crate::git::baseline::{generations, prune_generations, state_file, write_lock, Baseline};
use crate::git::cmd::capture;
use crate::git::donor::{self, Donor};
use crate::git::{tracked, Repo};
use anyhow::{bail, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::Path;
use std::time::SystemTime;

/// 用 `from`（缺省自动选择缓存最全的工作区）重建基线，源码固定在默认分支。
pub fn refresh(repo: &Repo, cfg: &Config, from: Option<&Path>) -> Result<Baseline> {
    let _lock = write_lock(repo)?;
    let seed = match from {
        Some(path) => Some(worktree_donor(repo, path)?),
        None => None,
    };
    let commit = repo
        .default_branches()
        .last()
        .and_then(|r| repo.commit(r))
        .or_else(|| seed.as_ref().map(|d| d.head.clone()))
        .or_else(|| repo.commit("HEAD"))
        .with_context(|| pick("仓库还没有任何提交", "the repository has no commits yet"))?;

    let dir = unique_sibling(&generations(repo).join("gen"));
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree)?;
    let result = build(repo, cfg, seed, &commit, &dir, &tree);
    match result {
        Ok(baseline) => {
            baseline.activate(repo, &overlays_in_use(repo))?;
            register_repo(repo)?;
            Ok(baseline)
        }
        Err(e) => {
            let _ = remove_any(&dir);
            Err(e)
        }
    }
}

fn worktree_donor(repo: &Repo, path: &Path) -> Result<Donor> {
    let wanted = canonical(path);
    repo.worktrees()?
        .iter()
        .filter_map(Donor::from_worktree)
        .find(|d| canonical(&d.root) == wanted)
        .with_context(|| {
            tr!(
                "{} 不是该仓库的工作区",
                "{} is not a worktree of this repository",
                path.display()
            )
        })
}

fn build(
    repo: &Repo,
    cfg: &Config,
    seed: Option<Donor>,
    commit: &str,
    dir: &Path,
    tree: &Path,
) -> Result<Baseline> {
    let git = &repo.git;
    let index = dir.join("index");
    // 当前已持有独占锁，不能再把旧基线列为候选（那需要共享锁）。
    let without_baseline = Config {
        warm_baseline: false,
        ..cfg.clone()
    };
    let donor = match seed {
        Some(d) => Some(d),
        None => donor::select(repo, commit, tree, &without_baseline, true, &[])
            .map(|s| s.donor)
            .or_else(|| largest_cache(repo, cfg)),
    };
    let donor = donor.with_context(|| {
        pick(
            "没有可用作来源的工作区",
            "no worktree can be used as the source",
        )
    })?;
    let can_clone = donor.shares_storage_with(tree);
    if !can_clone && cfg.fallback != Fallback::Overlay {
        bail!(pick("该卷不支持写时复制，热基线会占用完整空间；如需在 Linux 上叠加共享，请设置 fallback = \"overlay\"", "this volume does not support copy-on-write, so a warm baseline would take up its full size. To share it through an overlay on Linux, set fallback = \"overlay\""));
    }

    let changed = donor::changed_paths(repo, &donor.head, commit)
        .with_context(|| pick("无法比较提交", "cannot compare the commits"))?;
    let mut scan = tracked::scan(git, &donor, repo.hash, &changed, &repo.state_dir())?;
    if can_clone && !donor.has_private_checkout_config() {
        if let Err(e) = tracked::place(&mut scan, &donor.root, tree, &index) {
            crate::interrupt::check()?;
            crate::ui::detail(&tr!(
                "源码克隆未成功，改为正常检出: {e:#}",
                "could not clone the source files, using a normal checkout: {e:#}"
            ));
            remove_any(tree)?;
            remove_any(&index)?;
            std::fs::create_dir(tree)?;
        }
    }
    capture(git.detached(&repo.common_dir, tree, &index).args([
        "read-tree",
        "--reset",
        "-u",
        commit,
    ]))?;

    let worktrees = worktree_roots(repo);
    let report = place_caches(
        &CacheJob {
            src: &donor.root,
            dst: tree,
            unknown: scan.unknown(),
            worktrees: &worktrees,
            placement: if can_clone {
                Placement::Clone
            } else {
                Placement::FullCopy
            },
        },
        cfg,
        &mut git.detached(&repo.common_dir, tree, &index),
    )?;
    Ok(Baseline {
        generation: dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        commit: commit.to_owned(),
        created_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs(),
        caches: report.placed,
    })
}

fn largest_cache(repo: &Repo, cfg: &Config) -> Option<Donor> {
    repo.worktrees()
        .ok()?
        .iter()
        .filter_map(Donor::from_worktree)
        .max_by_key(|d| donor::cache_score(&d.root, cfg))
}

/// 删除当前基线。仍被叠加挂载引用的旧代会保留到挂载释放之后。
pub fn clear(repo: &Repo) -> Result<bool> {
    let _lock = write_lock(repo)?;
    let existed = Baseline::current(repo).is_some();
    remove_any(&state_file(repo))?;
    prune_generations(repo, None, &overlays_in_use(repo));
    Ok(existed)
}
