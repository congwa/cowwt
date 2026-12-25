//! `git worktree add` 的加速实现。
//!
//! 流程：git 创建空工作区 → 克隆源码并接管索引 → `git reset --hard` 收口 →
//! 带入缓存 → 执行 post-checkout。分支、参数校验与最终内容全部由 git 决定。

use super::populate::{place_caches, CacheJob, CacheReport, Placement};
use crate::config::{Config, Mode};
use crate::fs::{canonical, remove_any};
use crate::git::args::AddArgs;
use crate::git::cmd::{capture_text, exit_code, succeeds};
use crate::git::donor::{self, checkout_config_in, Selected};
use crate::git::repo::{resolve_git_dir, REGISTRY_WAIT};
use crate::git::tracked::{self, DonorScan};
use crate::git::{hooks, Git, Repo};
use crate::{interrupt, ui};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// 执行结果：要么已经处理完毕，要么应当用 [`hand_over`] 原样交给 git。
pub enum Outcome {
    Done(i32),
    PassThrough,
}

/// `args` 为 `worktree add` 之后的参数；`mode` 用于覆盖配置里的模式。
pub fn run(git: &Git, args: &[OsString], mode: Option<Mode>) -> Result<Outcome> {
    let Some(parsed) = AddArgs::parse(args) else {
        return Ok(Outcome::PassThrough);
    };
    // 不在仓库内、还没有提交等情况都由 git 自己处理和报错。
    let Ok(repo) = Repo::from_user_context(git) else {
        return Ok(Outcome::PassThrough);
    };
    let mut cfg = Config::load(config_root(&repo).as_deref());
    cfg.mode = mode.unwrap_or(cfg.mode);
    if !cfg.enabled {
        return Ok(Outcome::PassThrough);
    }

    let started = Instant::now();
    interrupt::install();
    let dst = git.effective_cwd()?.join(&parsed.path);
    let rollback = Rollback::prepare(&repo, &parsed, &dst);

    let registering = repo.registry_lock(true);
    if interrupt::requested() {
        return Ok(Outcome::Done(interrupt::EXIT_CODE));
    }
    let status = git
        .as_user()
        .args(["worktree", "add", "--no-checkout"])
        .args(&parsed.forward)
        .status()?;
    drop(registering);
    if !status.success() {
        return Ok(Outcome::Done(exit_code(status)));
    }
    let dst = canonical(&dst);

    let result = checkout(&repo, &cfg, &parsed, &dst);
    if interrupt::requested() {
        rollback.run(&dst);
        return Ok(Outcome::Done(interrupt::EXIT_CODE));
    }
    let done = match result {
        Ok(done) if done.reset_code == 0 => done,
        failed => {
            rollback.run(&dst);
            return failed.map(|d| Outcome::Done(d.reset_code));
        }
    };

    if !parsed.quiet {
        ui::note(&done.summary(started));
    }
    // 工作区此时已经完整可用，hook 无法启动只影响退出码，不能再触发回滚或重试。
    let code = hooks::run_post_checkout(git, &dst, &done.commit).unwrap_or_else(|e| {
        ui::warn(&tr!(
            "post-checkout hook 未能执行: {e:#}",
            "could not run the post-checkout hook: {e:#}"
        ));
        1
    });
    Ok(Outcome::Done(code))
}

/// 检查转交出去的 git 的间隔。
const HANDOVER_POLL: Duration = Duration::from_millis(5);
/// 收到中断后留给 git 自行收尾的时间，超过后转发终止信号。
const INTERRUPT_GRACE: Duration = Duration::from_secs(1);

/// 由原生 git 完成整个创建过程，返回退出码。
///
/// 只在登记阶段持有锁：之后的检出可能很久，期间运行的 hook 也可能要读取登记信息。
pub fn hand_over(git: &Git, cmd: &mut Command) -> Result<i32> {
    interrupt::install();
    let mut registering = Repo::from_user_context_unborn(git).ok().and_then(|repo| {
        let lock = repo.registry_lock(true)?;
        let before = repo.registered();
        Some((lock, repo, before))
    });
    if interrupt::requested() {
        return Ok(interrupt::EXIT_CODE);
    }
    let mut child = cmd.spawn().with_context(|| {
        tr!(
            "无法执行 {}",
            "cannot run {}",
            cmd.get_program().to_string_lossy()
        )
    })?;
    let started = Instant::now();
    let mut interrupted: Option<Instant> = None;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(exit_code(status));
        }
        registering = registering.filter(|(_, repo, before)| {
            started.elapsed() < REGISTRY_WAIT
                && repo
                    .registered()
                    .iter()
                    .all(|(name, at)| before.get(name) == Some(at))
        });
        if interrupt::requested()
            && interrupted.get_or_insert_with(Instant::now).elapsed() > INTERRUPT_GRACE
        {
            // 在终端按 Ctrl+C 时 git 也会收到信号；这里处理只有 cowwt 收到的情况。
            interrupt::terminate(&child);
            interrupted = Some(Instant::now());
        }
        std::thread::sleep(HANDOVER_POLL);
    }
}

/// 配置取自主工作区；裸仓库没有主工作区，只使用用户级配置。
pub fn config_root(repo: &Repo) -> Option<PathBuf> {
    // 常规布局下公共目录就是 `<主工作区>/.git`，不必再启动一次 git。
    let name = repo.common_dir.file_name()?;
    if name == ".git" {
        return repo.common_dir.parent().map(Path::to_path_buf);
    }
    repo.main_root()
}

struct Checkout {
    commit: String,
    reset_code: i32,
    adopted: usize,
    total: usize,
    source: Option<PathBuf>,
    caches: CacheReport,
}

impl Checkout {
    fn summary(&self, started: Instant) -> String {
        let secs = started.elapsed().as_secs_f64();
        match &self.source {
            Some(src) if self.adopted > 0 => tr!(
                "写时复制 {}/{} 个文件，{}，用时 {secs:.2}s（来源 {}）",
                "{}/{} files copy-on-write, {}, {secs:.2}s (from {})",
                self.adopted,
                self.total,
                self.caches.summary(),
                src.display()
            ),
            _ => tr!(
                "正常检出，{}，用时 {secs:.2}s",
                "normal checkout, {}, {secs:.2}s",
                self.caches.summary()
            ),
        }
    }
}

fn checkout(repo: &Repo, cfg: &Config, args: &AddArgs, dst: &Path) -> Result<Checkout> {
    let git = &repo.git;
    let commit = capture_text(git.at(dst).args(["rev-parse", "HEAD"]))?;
    let warm = cfg.mode == Mode::Warm;
    let selected = donor::select(repo, &commit, dst, cfg, warm, &[]);

    let mut scan = None;
    let mut adopted = 0;
    if let Some(sel) = &selected {
        match place_source(repo, sel, dst) {
            Ok((s, n)) => {
                scan = s;
                adopted = n;
            }
            Err(e) => {
                interrupt::check()?;
                ui::detail(&tr!(
                    "源码克隆未成功，改为正常检出: {e:#}",
                    "could not clone the source files, using a normal checkout: {e:#}"
                ));
                clear_worktree(dst)?;
            }
        }
    }

    let mut reset = git.at(dst);
    reset.args(["reset", "--hard", "--no-recurse-submodules"]);
    if args.quiet {
        reset.arg("--quiet");
    }
    let reset_code = exit_code(reset.status()?);
    let mut out = Checkout {
        commit,
        reset_code,
        adopted,
        total: scan.as_ref().map_or(0, |s| s.total()),
        source: selected.as_ref().map(|s| s.donor.root.clone()),
        caches: CacheReport::default(),
    };
    if reset_code != 0 || !warm {
        return Ok(out);
    }
    interrupt::check()?;
    // 缓存只是锦上添花，任何失败都不影响已经检出好的工作区。
    match bring_caches(repo, cfg, dst, selected, scan) {
        Ok(caches) => out.caches = caches,
        Err(e) => {
            interrupt::check()?;
            ui::warn(&tr!(
                "未能带入缓存: {e:#}",
                "could not bring caches along: {e:#}"
            ));
        }
    }
    Ok(out)
}

/// 克隆源码并写好索引。返回扫描结果与采纳的文件数。
fn place_source(repo: &Repo, sel: &Selected, dst: &Path) -> Result<(Option<DonorScan>, usize)> {
    let git = &repo.git;
    let mut scan = tracked::scan(git, &sel.donor, repo.hash, &sel.changed, &repo.state_dir())?;
    let git_dir = resolve_git_dir(dst)
        .with_context(|| pick("新工作区缺少 .git", "the new worktree has no .git"))?;
    // 这些情况下源文件不能代表目标应有的检出内容，仍可复用缓存，但源码交给 git。
    let special = git.overrides_checkout_config()
        || sel.donor.has_private_checkout_config()
        || checkout_config_in(&git_dir.join("config.worktree"))
        || is_sparse(git, dst);
    if special || scan.trusted() == 0 {
        return Ok((Some(scan), 0));
    }
    let n = tracked::place(&mut scan, &sel.donor.root, dst, &git_dir.join("index"))?;
    Ok((Some(scan), n))
}

fn is_sparse(git: &Git, dst: &Path) -> bool {
    capture_text(
        git.at(dst)
            .args(["config", "--type=bool", "--get", "core.sparseCheckout"]),
    )
    .is_ok_and(|v| v == "true")
}

fn bring_caches(
    repo: &Repo,
    cfg: &Config,
    dst: &Path,
    selected: Option<Selected>,
    scan: Option<DonorScan>,
) -> Result<CacheReport> {
    let git = &repo.git;
    let (donor, scan, can_clone, _hold) = match (selected, scan) {
        (Some(sel), Some(scan)) => (sel.donor.clone(), scan, true, Some(sel)),
        _ => match super::fill::fallback_source(repo, cfg, dst)? {
            Some((donor, scan)) => (donor, scan, false, None),
            None => return Ok(CacheReport::default()),
        },
    };
    let worktrees = super::fill::worktree_roots(repo);
    let job = CacheJob {
        src: &donor.root,
        dst,
        unknown: scan.unknown(),
        worktrees: &worktrees,
        placement: Placement::choose(cfg, &donor, repo, can_clone),
    };
    let report = place_caches(&job, cfg, &mut git.at(dst))?;
    mark_filled(dst);
    Ok(report)
}

/// 缓存就位的时间标记，之后据此判断缓存是否又有更新。
const FILLED_MARKER: &str = "cowwt-filled";

pub fn mark_filled(worktree: &Path) {
    if let Some(dir) = resolve_git_dir(worktree) {
        let _ = std::fs::write(dir.join(FILLED_MARKER), b"");
    }
}

/// 缓存就位时间；没有经过 cowwt 的工作区退而使用其创建时间。
pub fn filled_at(worktree: &Path) -> Option<std::time::SystemTime> {
    let dir = resolve_git_dir(worktree)?;
    [dir.join(FILLED_MARKER), worktree.join(".git")]
        .iter()
        .find_map(|p| p.metadata().ok()?.modified().ok())
}

/// 清空半成品工作区，只保留 `.git` 指针，让 git 从头检出。
fn clear_worktree(dst: &Path) -> Result<()> {
    if let Some(dir) = resolve_git_dir(dst) {
        remove_any(&dir.join("index"))?;
    }
    for entry in std::fs::read_dir(dst)? {
        let entry = entry?;
        if entry.file_name() != ".git" {
            remove_any(&entry.path())?;
        }
    }
    Ok(())
}

/// 失败或中断时撤销一切：注销工作区、删除新建的分支。
struct Rollback<'a> {
    repo: &'a Repo,
    /// 分支名与执行前的指向；`None` 表示原本不存在。
    branch: Option<(String, Option<String>)>,
    /// 目标目录原本就存在（git 允许使用空目录），回滚时要留着它。
    keep_dir: bool,
}

impl<'a> Rollback<'a> {
    fn prepare(repo: &'a Repo, args: &AddArgs, dst: &Path) -> Self {
        let branch = args.candidate_branch().map(|name| {
            let full = format!("refs/heads/{}", name.to_string_lossy());
            let old = repo.commit(&full);
            (full, old)
        });
        Self {
            repo,
            branch,
            keep_dir: dst.is_dir(),
        }
    }

    fn run(&self, dst: &Path) {
        ui::detail(pick(
            "回滚未完成的工作区",
            "rolling back the unfinished worktree",
        ));
        // 注销工作区与删除分支都会遍历登记信息。
        let _registry = self.repo.registry_lock(true);
        let head = capture_text(self.repo.git.at(dst).args(["symbolic-ref", "-q", "HEAD"])).ok();
        let removed = succeeds(
            self.repo
                .git_cmd()
                .args(["worktree", "remove", "--force", "--force"])
                .arg(dst),
        );
        if !removed {
            let _ = remove_any(dst);
            succeeds(self.repo.git_cmd().args(["worktree", "prune"]));
        }
        if self.keep_dir {
            let _ = std::fs::create_dir_all(dst);
        }
        // 只处理本次确实检出的那个分支，避免误删同名但无关的分支。
        if let Some((name, old)) = self.branch.as_ref().filter(|b| head.as_ref() == Some(&b.0)) {
            let mut cmd = self.repo.git_cmd();
            match old {
                None => {
                    let short = name.trim_start_matches("refs/heads/");
                    cmd.args(["branch", "-q", "-D", "--", short]);
                }
                Some(oid) => {
                    cmd.args(["update-ref", name, oid]);
                }
            }
            succeeds(&mut cmd);
        }
    }
}
