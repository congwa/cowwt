//! `git worktree remove` / `prune` 的配套处理：移交缓存、释放叠加挂载。
//! 真正的删除始终由 git 执行。

use super::add::{config_root, Outcome};
use super::baseline::{self, HandedOver};
use super::overlay::release_overlays;
use crate::commit::baseline::clean;
use crate::config::Config;
use crate::evidence::store;
use crate::fs::canonical;
use crate::git::cmd::{exit_code, run as run_cmd, succeeds};
use crate::git::repo::resolve_git_dir;
use crate::git::{Git, Repo, Worktree};
use crate::txn::registration::Removing;
use crate::{checkpoint, txn, ui};
use anyhow::{Context, Result};
use cowwt_decide::protocol::{drops_mark, Ended};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::cell::OnceCell;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitStatus;

/// `warm`：显式要求（或禁止）把缓存移交给热基线；`None` 按配置和时机自动决定。
pub fn run(git: &Git, args: &[OsString], warm: Option<bool>) -> Result<Outcome> {
    let repo = Repo::from_user_context(git).ok();
    if let Some(repo) = &repo {
        txn::tidy(repo);
        clean(repo);
    }
    let mut mark = None;
    if let (Some(repo), Some((name, force))) = (&repo, parse(args)) {
        if let Some(tree) = resolve(repo, &git.effective_cwd()?, name) {
            let dirty = OnceCell::new();
            let is_dirty = || *dirty.get_or_init(|| is_dirty(repo, &tree.root));
            if git_will_remove(&tree, force, is_dirty) {
                hand_over(repo, &tree, warm, is_dirty)?;
                mark = begin_removal(repo, &tree)?;
            }
        }
    }
    // git 动手之前会先遍历登记信息。删除本身可能很久，期间不占锁，以免挡住别人创建。
    if let Some(repo) = &repo {
        repo.await_registrations();
    }
    checkpoint::reach("remove.marked");
    let status = git
        .as_user()
        .args(["worktree", "remove"])
        .args(args)
        .status();
    let ended = status.as_ref().map_or(Ended::NotStarted, |s| ended(*s));
    if let Some(mark) = mark.filter(|_| drops_mark(ended)) {
        mark.withdraw();
    }
    let status = status?;
    if let Some(repo) = &repo {
        store::sweep(&repo.state_dir());
    }
    Ok(Outcome::Done(exit_code(status)))
}

/// 拒绝移除时 git 以 128 退出，用法不对时是 129，两种都什么也没有删。其余的失败都可能
/// 已经删掉一部分：Windows 上被强制终止的进程也有普通的退出码。登记随之消失的，标记留
/// 不留都一样。
fn ended(status: ExitStatus) -> Ended {
    match status.code() {
        Some(0 | 128 | 129) => Ended::Exited,
        _ => Ended::Killed,
    }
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

/// git 会拒绝的移除，不能先动缓存和挂载。
fn git_will_remove(tree: &Worktree, force: usize, is_dirty: impl Fn() -> bool) -> bool {
    let is_locked = || resolve_git_dir(&tree.root).is_some_and(|d| d.join("locked").exists());
    (force > 0 || !is_dirty()) && (force > 1 || !is_locked())
}

/// 把缓存移交给热基线。
fn hand_over(
    repo: &Repo,
    tree: &Worktree,
    warm: Option<bool>,
    is_dirty: impl Fn() -> bool,
) -> Result<()> {
    let cfg = Config::load(config_root(repo).as_deref());
    let wanted = warm.unwrap_or_else(|| {
        cfg.enabled && cfg.warm_baseline && is_merged(repo, tree) && !is_dirty()
    });
    if !wanted {
        return Ok(());
    }
    let explicit = warm == Some(true);
    match baseline::hand_over(repo, &cfg, &tree.root, explicit) {
        Ok(HandedOver::Done(record)) => ui::note(&tr!(
            "已更新热基线（{}）",
            "warm baseline updated ({})",
            ui::list(&record.names())
        )),
        Err(e) if explicit => {
            return Err(e.context(pick(
                "没有更新热基线，工作区未删除；可以去掉 --warm 直接移除，或先用 cowwt baseline refresh --from 以它为准重建热基线",
                "the warm baseline was not updated, so the worktree was not removed; remove it without --warm, or rebuild the baseline from it first with cowwt baseline refresh --from",
            )));
        }
        Ok(HandedOver::Kept(e)) | Err(e) => ui::detail(&tr!(
            "未更新热基线: {e:#}",
            "warm baseline not updated: {e:#}"
        )),
    }
    Ok(())
}

/// 建立移除标记，再释放挂载。移交期间工作区还完好，别的命令照样可以从它克隆，所以移交
/// 之后才标记；从这里起它随时会被删掉。
fn begin_removal(repo: &Repo, tree: &Worktree) -> Result<Option<Removing>> {
    // 标记只是让别人少走弯路，建不了也不影响移除。
    let mark = tree.git_dir().and_then(|dir| match Removing::mark(&dir) {
        Ok(mark) => Some(mark),
        Err(e) => {
            ui::detail(&tr!(
                "无法在 {} 里标记正在移除: {e}",
                "cannot mark the removal in {}: {e}",
                dir.display()
            ));
            None
        }
    });
    let root = canonical(&tree.root);
    let released = release_overlays(repo, |m| canonical(&m.worktree) == root).with_context(|| {
        pick(
            "缓存挂载仍在使用，工作区未删除",
            "cache mounts are still in use, so the worktree was not removed",
        )
    });
    if let Err(e) = released {
        if let Some(mark) = mark.filter(|_| drops_mark(Ended::NotStarted)) {
            mark.withdraw();
        }
        return Err(e);
    }
    Ok(mark)
}

fn is_dirty(repo: &Repo, root: &Path) -> bool {
    run_cmd(
        repo.git
            .at(root)
            .args(["status", "--porcelain", "--ignore-submodules=none"]),
    )
    .map_or(true, |o| !o.status.success() || !o.stdout.is_empty())
}

/// 分支已经合并到默认分支。
fn is_merged(repo: &Repo, tree: &Worktree) -> bool {
    let Some(head) = &tree.head else {
        return false;
    };
    repo.default_branches().iter().any(|(_, commit)| {
        succeeds(
            repo.git_cmd()
                .args(["merge-base", "--is-ancestor", head, commit]),
        )
    })
}

/// `git worktree prune`：git 清理之后，释放所属工作区已不存在的挂载。
pub fn prune(git: &Git, args: &[OsString]) -> Result<Outcome> {
    let dry_run = args.iter().any(|a| a == "-n" || a == "--dry-run");
    if !dry_run {
        if let Ok(repo) = Repo::from_user_context(git) {
            txn::tidy(&repo);
            clean(&repo);
        }
    }
    let registry = Repo::from_user_context(git)
        .ok()
        .and_then(|repo| repo.registry_lock(true));
    let status = git
        .as_user()
        .args(["worktree", "prune"])
        .args(args)
        .status()?;
    drop(registry);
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
