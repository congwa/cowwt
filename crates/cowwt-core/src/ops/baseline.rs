//! 热基线的建立与反哺。

use super::fill::worktree_roots;
use super::populate::{
    install_caches, overlays_in_use, prepare_caches, register_repo, CacheJob, CacheReport, Dirs,
    Placement,
};
use crate::config::{Config, Fallback, Verify};
use crate::evidence::Rules;
use crate::fs::{canonical, unique_sibling, Anchor};
use crate::git::baseline::{
    generations, prune_generations, state_file, write_lock, write_lock_after_readers, Baseline,
    FORMAT,
};
use crate::git::cmd::capture;
use crate::git::donor::{self, Donor};
use crate::git::tracked::{self, Target};
use crate::git::{Repo, Worktree};
use crate::sched::{self, priority, quota};
use crate::txn::leaving;
use crate::txn::{self, Txn};
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::Path;
use std::time::SystemTime;

/// 用 `from`（缺省自动选择缓存最全的工作区）重建基线，源码固定在默认分支。
/// 以后台优先级运行。
pub fn refresh(repo: &Repo, cfg: &Config, from: Option<&Path>) -> Result<Baseline> {
    sched::set_jobs(cfg.jobs);
    priority::background(|| refresh_now(repo, cfg, from, &Turn::Wait))
}

/// 基线正被别的命令占着时怎么办。
pub enum Turn<'a> {
    /// 一直等到轮到自己。
    Wait,
    /// 别的命令正在重建基线就放弃：排队只会把基线从头再建一遍，而最后留下来的只有一份。
    /// 占用方都只是在读取时等它们读完，等过之后用所给的判断再确认一次还值不值得做。
    Yield(&'a dyn Fn() -> bool),
}

/// 移除工作区之前把它的缓存移交给基线。调用方正等着这条命令返回，所以与新建一样
/// 按普通优先级尽快做完，不放到后台优先级里慢慢来。
pub fn hand_over(repo: &Repo, cfg: &Config, from: &Path, turn: &Turn) -> Result<Baseline> {
    sched::set_jobs(cfg.jobs);
    sched::set_eager(true);
    let _foreground = quota::foreground();
    refresh_now(repo, cfg, Some(from), turn)
}

fn refresh_now(repo: &Repo, cfg: &Config, from: Option<&Path>, turn: &Turn) -> Result<Baseline> {
    let _active = txn::enter(repo)?;
    txn::tidy(repo);
    let trees = repo.worktrees()?;
    let _lock = match turn {
        Turn::Wait => write_lock(repo)?,
        Turn::Yield(still_worth) => {
            let (lock, waited) = write_lock_after_readers(repo)?.with_context(|| {
                pick(
                    "热基线正在被其他命令使用",
                    "the warm baseline is in use by another command",
                )
            })?;
            // 等待期间，别的移除可能已经把基线换成了更新的。
            ensure!(
                !waited || still_worth(),
                pick(
                    "热基线已经由其他命令更新",
                    "the warm baseline has already been updated by another command"
                )
            );
            lock
        }
    };
    let seed = match from {
        Some(path) => Some(worktree_donor(&trees, path)?),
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
    let result = build(repo, cfg, &trees, seed, &commit, &dir, &tree);
    let (baseline, missed) = match result {
        Ok(built) => built,
        Err(e) => {
            let _ = txn::discard_state(repo, &dir);
            return Err(e);
        }
    };
    // 源里有、这一次却没带进来的缓存，如果现有基线里有，换过去就等于把它丢了。
    let lost: Vec<String> = Baseline::current(repo)
        .map(|old| old.caches)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| missed.contains(c) && !baseline.caches.contains(c))
        .collect();
    if !lost.is_empty() {
        let _ = txn::discard_state(repo, &dir);
        let names = lost.join(pick("、", ", "));
        bail!(tr!(
            "{names} 没能带入（原因可用 COWWT_VERBOSE=1 查看），保留现有的热基线",
            "could not bring along {names} (see why with COWWT_VERBOSE=1), so the current warm baseline is kept"
        ));
    }
    baseline.activate(repo, &overlays_in_use(repo))?;
    // 卸载时据此清理仓库里的状态；登记不上不影响已经换好的基线。
    if let Err(e) = register_repo(repo) {
        crate::ui::detail(&format!("{e:#}"));
    }
    Ok(baseline)
}

fn worktree_donor(trees: &[Worktree], path: &Path) -> Result<Donor> {
    let wanted = canonical(path);
    trees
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
    trees: &[Worktree],
    seed: Option<Donor>,
    commit: &str,
    dir: &Path,
    tree: &Path,
) -> Result<(Baseline, Vec<String>)> {
    let git = &repo.git;
    let index = dir.join("index");
    // 当前已持有独占锁，不能再把旧基线列为候选（那需要共享锁）。
    let without_baseline = Config {
        warm_baseline: false,
        ..cfg.clone()
    };
    let donor = match seed {
        Some(d) => Some(d),
        None => donor::select(repo, trees, commit, tree, &without_baseline, true)
            .map(|s| s.donor)
            .or_else(|| largest_cache(repo, trees, cfg)),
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

    let mut scan = tracked::scan_readable(git, &donor, repo.hash, Some(commit), &repo.state_dir())?;
    let txn = Txn::beside(repo, tree)?;
    // 基线不是工作区，属性文件的相对路径以来源工作区为准。
    let home = canonical(&donor.root);
    let rules = Rules::read(
        repo.git_cmd(),
        &repo.common_dir,
        &home,
        &donor.root,
        scan.index(),
    )?;
    if can_clone && !donor.has_private_checkout_config() && !rules.needs_checkout() {
        let target = Target {
            tree,
            git_dir: &repo.common_dir,
            index: &index,
            scratch: txn.stage().join("attributes"),
            rules: &rules,
            verify_content: cfg.verify == Verify::Content,
        };
        let state = repo.state_dir();
        if let Err(e) = tracked::place(git, &state, &mut scan, &donor.root, &target) {
            crate::interrupt::check()?;
            crate::ui::detail(&tr!(
                "源码克隆未成功，改为正常检出: {e:#}",
                "could not clone the source files, using a normal checkout: {e:#}"
            ));
            txn::discard_state(repo, tree)?;
            txn::discard_state(repo, &index)?;
            std::fs::create_dir(tree)?;
        }
    }
    let mut checkout = git.detached(&repo.common_dir, tree, &index);
    checkout.arg("-c").arg(rules.attributes_option());
    capture(checkout.args(["read-tree", "--reset", "-u", commit]))?;

    // 单个配置文件可能含有密钥，不长期留在隐藏目录里。
    let mut report = CacheReport::default();
    let job = CacheJob {
        repo,
        cfg,
        dst: tree,
        present: tree,
        worktrees: &worktree_roots(trees),
        dirs: Some(Dirs {
            unknown: scan.unknown().to_vec(),
            root: donor.root,
            placement: if can_clone {
                Placement::Clone
            } else {
                Placement::FullCopy
            },
        }),
        local: None,
        missed: Default::default(),
    };
    let ask = || git.detached(&repo.common_dir, tree, &index);
    let ready = prepare_caches(&job, txn.stage(), &ask)?;
    crate::interrupt::check()?;
    install_caches(
        &job,
        ready,
        &repo.common_dir,
        // 询问用的是基线自己的索引，主工作区的索引怎么变都与它无关。
        &index,
        &Anchor::open(tree)?,
        &|| true,
        &ask,
        &mut report,
    )?;
    txn.finish();
    let missed = job.missed.take();
    let baseline = Baseline {
        format: FORMAT,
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
    };
    Ok((baseline, missed))
}

fn largest_cache(repo: &Repo, trees: &[Worktree], cfg: &Config) -> Option<Donor> {
    let departing = leaving::departing(repo);
    trees
        .iter()
        .filter(|w| !departing.contains(w))
        .filter_map(Donor::from_worktree)
        .max_by_key(|d| donor::cache_score(&d.root, cfg))
}

/// 删除当前基线。仍被叠加挂载引用的旧代会保留到挂载释放之后。
pub fn clear(repo: &Repo) -> Result<bool> {
    let _active = txn::enter(repo)?;
    let _lock = write_lock(repo)?;
    let existed = Baseline::current(repo).is_some();
    txn::discard_state(repo, &state_file(repo))?;
    prune_generations(repo, None, &overlays_in_use(repo));
    Ok(existed)
}
