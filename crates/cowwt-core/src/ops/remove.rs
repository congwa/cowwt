//! `git worktree remove` / `prune` 的配套处理：反哺基线、释放叠加挂载。
//! 真正的删除始终由 git 执行。

use super::add::{config_root, filled_at, Outcome};
use super::baseline::{self, Turn};
use super::populate::release_overlays;
use crate::config::Config;
use crate::evidence::store;
use crate::fs::canonical;
use crate::git::baseline::Baseline;
use crate::git::cmd::{exit_code, run as run_cmd, succeeds};
use crate::git::donor::{wanted, Donor};
use crate::git::repo::resolve_git_dir;
use crate::git::{Git, Repo, Worktree};
use crate::txn::leaving::{self, Leaving};
use crate::{checkpoint, txn, ui};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// `warm`：显式要求（或禁止）把缓存反哺给热基线；`None` 按配置和时机自动决定。
pub fn run(git: &Git, args: &[OsString], warm: Option<bool>) -> Result<Outcome> {
    let repo = Repo::from_user_context(git).ok();
    if let Some(repo) = &repo {
        txn::tidy(repo);
    }
    // 一直持有到 git 删完为止。
    let mut leaving = None;
    if let (Some(repo), Some((name, force))) = (&repo, parse(args)) {
        if let Some(tree) = resolve(repo, &git.effective_cwd()?, name) {
            leaving = before_removal(repo, &tree, force, warm)?;
        }
    }
    // git 动手之前会先遍历登记信息。删除本身可能很久，期间不占锁，以免挡住别人创建。
    if let Some(repo) = &repo {
        repo.await_registrations();
    }
    checkpoint::reach("remove.leaving");
    let status = git
        .as_user()
        .args(["worktree", "remove"])
        .args(args)
        .status()?;
    drop(leaving);
    if let Some(repo) = &repo {
        store::sweep(&repo.state_dir());
    }
    Ok(Outcome::Done(exit_code(status)))
}

/// 返回目标与 `--force` 次数；不认识的写法返回 `None`，只做原样转发。
fn parse(args: &[OsString]) -> Option<(&OsStr, usize)> {
    let mut force = 0;
    let mut name = None;
    for arg in args {
        match arg.to_str() {
            Some("-f" | "--force") => force += 1,
            Some("-ff") => force += 2,
            Some("--") => {}
            Some(s) if s.starts_with('-') => return None,
            _ if name.is_none() => name = Some(arg.as_os_str()),
            _ => return None,
        }
    }
    Some((name?, force))
}

/// 与 git 相同：先按路径匹配，再按唯一的路径后缀匹配。主工作区不可删除，不返回。
fn resolve(repo: &Repo, cwd: &Path, name: &OsStr) -> Option<Worktree> {
    let linked: Vec<Worktree> = repo.worktrees().ok()?.into_iter().skip(1).collect();
    let path = canonical(&cwd.join(name));
    if let Some(hit) = linked.iter().find(|w| canonical(&w.root) == path) {
        return Some(hit.clone());
    }
    let mut hits = linked.iter().filter(|w| w.root.ends_with(name));
    match (hits.next(), hits.next()) {
        (Some(only), None) => Some(only.clone()),
        _ => None,
    }
}

/// 移交缓存、释放挂载。返回的标记要一直持有到 git 删完为止。
fn before_removal(
    repo: &Repo,
    tree: &Worktree,
    force: usize,
    warm: Option<bool>,
) -> Result<Option<Leaving>> {
    let dirty = is_dirty(repo, &tree.root);
    let locked = resolve_git_dir(&tree.root).is_some_and(|d| d.join("locked").exists());
    // git 会拒绝这次删除，此时不能先动缓存和挂载。
    if (dirty && force == 0) || (locked && force < 2) {
        return Ok(None);
    }
    let cfg = Config::load(config_root(repo).as_deref());
    let harvest = match warm {
        Some(explicit) => explicit,
        None => cfg.enabled && cfg.warm_baseline && !dirty && worth_harvesting(repo, &cfg, tree),
    };
    if harvest {
        // 只有明确要求移交时才值得为别的重建排队。
        let still_worth = || worth_harvesting(repo, &cfg, tree);
        let turn = match warm {
            Some(true) => Turn::Wait,
            _ => Turn::Yield(&still_worth),
        };
        match baseline::hand_over(repo, &cfg, &tree.root, &turn) {
            Ok(b) => ui::note(&tr!(
                "已更新热基线（{}）",
                "warm baseline updated ({})",
                b.caches.join(pick("、", ", "))
            )),
            Err(e) if warm == Some(true) => {
                return Err(e.context(pick(
                    "反哺热基线失败，工作区未删除",
                    "could not update the warm baseline, so the worktree was not removed",
                )));
            }
            Err(e) => ui::detail(&tr!(
                "未更新热基线: {e:#}",
                "warm baseline not updated: {e:#}"
            )),
        }
    }
    // 移交期间它还完好，别的命令照样可以从它克隆。从这里起它随时会被删掉：之后开始的
    // 命令不再把它选作来源，已经在读它的等它们读完。
    let leaving = leaving::mark(repo, tree);
    let root = canonical(&tree.root);
    release_overlays(repo, |m| canonical(&m.worktree) == root).with_context(|| {
        pick(
            "缓存挂载仍在使用，工作区未删除",
            "cache mounts are still in use, so the worktree was not removed",
        )
    })?;
    Ok(leaving)
}

fn is_dirty(repo: &Repo, root: &Path) -> bool {
    run_cmd(
        repo.git
            .at(root)
            .args(["status", "--porcelain", "--ignore-submodules=none"]),
    )
    .map_or(true, |o| !o.status.success() || !o.stdout.is_empty())
}

/// 自动反哺的条件：分支已合并、能零拷贝移交，且缓存比现有基线新。
fn worth_harvesting(repo: &Repo, cfg: &Config, tree: &Worktree) -> bool {
    let Some(head) = &tree.head else {
        return false;
    };
    let merged = repo.default_branches().iter().any(|branch| {
        succeeds(
            repo.git_cmd()
                .args(["merge-base", "--is-ancestor", head, branch]),
        )
    });
    if !merged {
        return false;
    }
    let Some(newest) = newest_cache_change(&tree.root, cfg) else {
        return false;
    };
    let baseline =
        Baseline::current(repo).map(|b| SystemTime::UNIX_EPOCH + Duration::from_secs(b.created_at));
    let since = filled_at(&tree.root).max(baseline);
    if since.is_some_and(|t| newest <= t) {
        return false;
    }
    let state = repo.state_dir();
    std::fs::create_dir_all(&state).is_ok()
        && Donor::from_worktree(tree).is_some_and(|d| d.shares_storage_with(&state))
}

/// 根目录及一级子目录里各缓存目录最近一次结构变化的时间。
fn newest_cache_change(root: &Path, cfg: &Config) -> Option<SystemTime> {
    /// 足以覆盖 `node_modules/<包>` 与 `target/debug/build`。
    const DEPTH: usize = 2;
    fn newest(dir: &Path, depth: usize) -> Option<SystemTime> {
        let own = dir.metadata().ok()?.modified().ok();
        if depth == 0 {
            return own;
        }
        let nested = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| newest(&e.path(), depth - 1))
            .max();
        own.max(nested)
    }
    let mut found = None;
    let mut visit = |dir: &Path, prefix: &str| -> Vec<(std::path::PathBuf, String)> {
        let mut rest = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if wanted(&name, cfg) {
                found = found.max(newest(&entry.path(), DEPTH));
            } else if !name.starts_with('.') {
                rest.push((entry.path(), name + "/"));
            }
        }
        rest
    };
    for (dir, prefix) in visit(root, "") {
        visit(&dir, &prefix);
    }
    found
}

/// `git worktree prune`：git 清理之后，释放所属工作区已不存在的挂载。
pub fn prune(git: &Git, args: &[OsString]) -> Result<Outcome> {
    let registry = Repo::from_user_context(git)
        .ok()
        .and_then(|repo| repo.registry_lock(true));
    let status = git
        .as_user()
        .args(["worktree", "prune"])
        .args(args)
        .status()?;
    drop(registry);
    let dry_run = args.iter().any(|a| a == "-n" || a == "--dry-run");
    if status.success() && !dry_run {
        if let Ok(repo) = Repo::from_user_context(git) {
            store::sweep(&repo.state_dir());
            let freed = release_overlays(&repo, |m| !m.worktree.join(".git").exists())?;
            if freed > 0 {
                ui::note(&tr!(
                    "释放了 {freed} 处失效的缓存挂载",
                    "released {freed} stale cache mounts"
                ));
            }
        }
    }
    Ok(Outcome::Done(exit_code(status)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_removal_arguments() {
        let v = |s: &[&str]| s.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(parse(&v(&["x"])), Some((OsStr::new("x"), 0)));
        assert_eq!(
            parse(&v(&["-f", "x", "--force"])),
            Some((OsStr::new("x"), 2))
        );
        assert_eq!(parse(&v(&["--later", "x"])), None);
        assert_eq!(parse(&v(&["x", "y"])), None);
        assert_eq!(parse(&v(&[])), None);
    }
}
