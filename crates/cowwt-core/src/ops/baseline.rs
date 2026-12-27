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
use crate::git::donor::{self, Donor, Selected};
use crate::git::tracked::{self, Target, Unknown};
use crate::git::{Repo, Worktree};
use crate::sched::{self, priority, quota};
use crate::txn::{self, Txn};
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::{Path, PathBuf};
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
        Some(path) => Some(worktree_donor(repo, &trees, path)?),
        None => None,
    };
    let commit = repo
        .default_branches()
        .last()
        .and_then(|r| repo.commit(r))
        .or_else(|| seed.as_ref().map(|s| s.donor.head.clone()))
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
    // 没带进来的缓存如果现有基线里有，换过去就等于把它丢了。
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

fn worktree_donor(repo: &Repo, trees: &[Worktree], path: &Path) -> Result<Selected> {
    let wanted = canonical(path);
    let tree = trees
        .iter()
        .find(|w| Donor::from_worktree(w).is_some() && canonical(&w.root) == wanted)
        .with_context(|| {
            tr!(
                "{} 不是该仓库的工作区",
                "{} is not a worktree of this repository",
                path.display()
            )
        })?;
    Selected::worktree(repo, tree).with_context(|| {
        tr!(
            "{} 正在被移除，或上一次移除没有完成",
            "{} is being removed, or an earlier removal of it did not finish",
            path.display()
        )
    })
}

fn build(
    repo: &Repo,
    cfg: &Config,
    trees: &[Worktree],
    seed: Option<Selected>,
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
    let selected = match seed {
        Some(s) => Some(s),
        None => donor::select(repo, trees, commit, tree, &without_baseline, true)
            .or_else(|| largest_cache(repo, trees, cfg)),
    };
    let mut selected = selected.with_context(|| {
        pick(
            "没有可用作来源的工作区",
            "no worktree can be used as the source",
        )
    })?;
    // 选源时已经避开正在被移除的工作区。重建可能以后台优先级进行很久，不让移除来源的
    // 命令为它等着：来源中途被删时这一次带不进来，现有的基线照旧保留。
    selected.finished_reading();
    let donor = selected.donor;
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
            placement: placement(can_clone),
        }),
        local: None,
        missed: Default::default(),
    };
    let ask = || git.detached(&repo.common_dir, tree, &index);
    let target = Anchor::open(tree)?;
    // 现有的一代里，上级目录仍在检出结果中的缓存。上级目录已经从默认分支删除的到不了新
    // 工作区，留着只会让以后每次重建都多克隆一遍。要在带入缓存之前看：之后那个目录可能
    // 只是被别的缓存撑着。
    let old = Baseline::current(repo);
    let reachable: Vec<PathBuf> = old
        .iter()
        .flat_map(|old| &old.caches)
        .map(PathBuf::from)
        .filter(|rel| rel.parent().is_some_and(|dir| tree.join(dir).is_dir()))
        .collect();
    // 返回到此为止带入的缓存数。
    let mut bring = |job: &CacheJob, stage: &Path| -> Result<usize> {
        let ready = prepare_caches(job, stage, &ask)?;
        crate::interrupt::check()?;
        // 询问用的是基线自己的索引，主工作区的索引怎么变都与它无关。
        let git_dir = &repo.common_dir;
        install_caches(
            job,
            ready,
            git_dir,
            &index,
            &target,
            &|| true,
            &ask,
            &mut report,
        )?;
        Ok(report.placed.len())
    };
    let from_source = bring(&job, txn.stage())?;
    let mut missed = job.missed.take();
    // 来源里没有、现有的一代里有的缓存接着带上：只是这个工作区里没有，不代表以后新建的
    // 工作区用不着。来源里有却没带进来的不用旧的顶替，留给调用方决定要不要切换。
    // 当前持有独占锁，读现有的一代是安全的。
    //
    // 这些缓存是照着上一代的源码构建的，而这一代的源码来自另一个工作区。两代之间改过的
    // 文件如果带着比旧产物更早的修改时间，靠修改时间判断新旧的构建工具会把旧产物当成
    // 最新的。所以先要知道改过哪些文件：比不出来（上一代的提交已被回收）就不带。
    let changed = old
        .as_ref()
        .and_then(|old| donor::changed_between(repo, &old.commit, commit));
    if let (Some(old), Some(changed)) = (&old, changed) {
        let root = old.tree(repo);
        let unknown: Vec<Unknown> = reachable
            .into_iter()
            .filter(|rel| !missed.iter().any(|m| Path::new(m) == rel))
            .filter(|rel| root.join(rel).is_dir() && !tree.join(rel).exists())
            .map(|rel| Unknown { rel, is_dir: true })
            .collect();
        if !unknown.is_empty() {
            let stage = txn.stage().join("kept");
            std::fs::create_dir(&stage)?;
            let kept = CacheJob {
                dirs: Some(Dirs {
                    unknown,
                    root,
                    placement: placement(can_clone),
                }),
                missed: Default::default(),
                ..job
            };
            let all = bring(&kept, &stage)?;
            missed.extend(kept.missed.take());
            if all > from_source && freshen(tree, &changed)? > 0 {
                // 让索引记下新的时间，以后新建时这些文件仍然可以直接克隆。对不上的由 git
                // 重新写出，不影响安全，所以不看结果。
                let mut refresh = git.detached(&repo.common_dir, tree, &index);
                refresh.arg("-c").arg(rules.attributes_option());
                let _ = capture(refresh.args(["update-index", "-q", "--refresh"]));
            }
        }
    }
    txn.finish();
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

/// 把 `paths` 里的普通文件的修改时间设为现在，返回改了多少个。设不了就是错误：
/// 留着旧时间等于让过期的构建产物继续被当成最新的。
fn freshen(tree: &Path, paths: &[PathBuf]) -> Result<usize> {
    let now = SystemTime::now();
    let mut done = 0;
    for rel in paths {
        let at = tree.join(rel);
        if at.symlink_metadata().is_ok_and(|m| m.is_file()) {
            crate::fs::set_mtime(&at, now)
                .with_context(|| tr!("无法更新 {}", "cannot update {}", at.display()))?;
            done += 1;
        }
    }
    Ok(done)
}

fn placement(can_clone: bool) -> Placement {
    if can_clone {
        Placement::Clone
    } else {
        Placement::FullCopy
    }
}

/// 缓存最多的工作区；正在被移除的不算。
fn largest_cache(repo: &Repo, trees: &[Worktree], cfg: &Config) -> Option<Selected> {
    let mut trees: Vec<&Worktree> = trees.iter().filter(|w| !w.bare).collect();
    trees.sort_by_cached_key(|w| std::cmp::Reverse(donor::cache_score(&w.root, cfg)));
    trees.into_iter().find_map(|w| Selected::worktree(repo, w))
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
