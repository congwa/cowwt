//! `git worktree add` 的加速实现。
//!
//! 流程：git 创建空工作区 → 在暂存区克隆源码、不覆盖地装入并接管索引 →
//! `git reset --hard` 收口 → 带入缓存 → 执行 post-checkout。
//! 分支、参数校验与最终内容全部由 git 决定。

use super::fill::worktree_roots;
use super::populate::{place_caches, register_repo, sources, CacheJob};
use super::rollback::{Manifest, Rollback};
use crate::config::{Config, Mode, Verify};
use crate::evidence::Rules;
use crate::fs::canonical;
use crate::git::args::AddArgs;
use crate::git::cmd::exit_code;
use crate::git::donor::{self, checkout_config_in, Selected};
use crate::git::repo::{resolve_git_dir, REGISTRY_WAIT};
use crate::git::tracked::{self, DonorScan, Target};
use crate::git::{hooks, Git, Repo, Worktree};
use crate::sched::{self, quota};
use crate::txn::registration::Registration;
use crate::txn::{self, refs, Txn};
use crate::{interrupt, ui};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// 执行结果：要么已经处理完毕，要么应当用 [`hand_over`] 原样交给 git。
pub enum Outcome {
    /// 工作区可用；退出码非零说明 hook 失败。对删除类命令，就是 git 的退出码。
    Done(i32),
    /// 创建失败或被中断。目录里有别人的内容时可能仍然存在，但不能使用。
    Failed(i32),
    PassThrough,
}

/// 命令行对配置的临时覆盖。
#[derive(Debug, Default, Clone, Copy)]
pub struct Overrides {
    pub mode: Option<Mode>,
    pub verify: Option<Verify>,
}

/// `args` 为 `worktree add` 之后的参数。
pub fn run(git: &Git, args: &[OsString], overrides: Overrides) -> Result<Outcome> {
    let Some(parsed) = AddArgs::parse(args) else {
        return Ok(Outcome::PassThrough);
    };
    // 不在仓库内、还没有提交等情况都由 git 自己处理和报错。
    let Ok(repo) = Repo::from_user_context(git) else {
        return Ok(Outcome::PassThrough);
    };
    let mut cfg = Config::load(config_root(&repo).as_deref());
    cfg.mode = overrides.mode.unwrap_or(cfg.mode);
    cfg.verify = overrides.verify.unwrap_or(cfg.verify);
    if !cfg.enabled {
        return Ok(Outcome::PassThrough);
    }

    let started = Instant::now();
    interrupt::install();
    sched::set_jobs(cfg.jobs);
    sched::set_eager(true);
    let foreground = quota::foreground();
    let active = match txn::enter(&repo) {
        Ok(active) => active,
        Err(e) => {
            interrupt::check()?;
            ui::detail(&format!("{e:#}"));
            return Ok(Outcome::PassThrough);
        }
    };
    txn::tidy(&repo);
    let dst = git.effective_cwd()?.join(&parsed.path);
    let rollback = Rollback {
        repo: &repo,
        branch: parsed
            .candidate_branch()
            .map(|name| refs::Before::read(&repo, &name.to_string_lossy())),
        reset_branch: parsed.reset_branch,
        keep_dir: dst.is_dir(),
    };

    let registering = repo.registry_lock(true);
    if interrupt::requested() {
        return Ok(Outcome::Failed(interrupt::EXIT_CODE));
    }
    let status = git
        .as_user()
        .args(["worktree", "add", "--no-checkout"])
        .args(&parsed.forward)
        .status()?;
    if !status.success() {
        return Ok(Outcome::Failed(exit_code(status)));
    }
    // 释放登记锁之前就要留下标记，此后路径和名称被别人重新使用也能分辨。
    let mine = Registration::claim(&repo, &canonical(&dst))
        .map_err(|e| ui::detail(&format!("{e:#}")))
        .ok();
    drop(registering);
    let trees = repo.worktrees()?;
    let created = find_created(&repo, &trees, &canonical(&dst))?;

    let mut work = Work {
        repo: &repo,
        cfg: &cfg,
        trees: &trees,
        created: &created,
        quiet: parsed.quiet,
        txn: None,
        manifest: Manifest::default(),
    };
    let result = work.checkout();
    let Work { txn, manifest, .. } = work;
    if interrupt::requested() && !manifest.caches.committed {
        rollback.run(&created, mine.as_ref(), txn, &manifest);
        return Ok(Outcome::Failed(interrupt::EXIT_CODE));
    }
    let done = match result {
        Ok(done) if done.reset_code == 0 => done,
        failed => {
            rollback.run(&created, mine.as_ref(), txn, &manifest);
            return failed.map(|d| Outcome::Failed(d.reset_code));
        }
    };
    if let Some(txn) = txn {
        txn.finish();
    }
    if let Some(mine) = mine {
        mine.release();
    }
    if !parsed.quiet {
        ui::note(&done.summary(started, &manifest));
    }
    // 卸载时据此清理仓库里的状态。
    if let Err(e) = register_repo(&repo) {
        ui::detail(&format!("{e:#}"));
    }
    // hook 可能运行很久，不能让后台去重一直等着它。
    drop(foreground);
    drop(active);
    if interrupt::requested() {
        // 工作区已经完整，与 hook 执行期间被中断一样保留它。
        return Ok(Outcome::Done(interrupt::EXIT_CODE));
    }
    let commit = created.head.as_deref().unwrap_or_default();
    // 工作区此时已经完整可用，hook 无法启动只影响退出码，不能再触发回滚或重试。
    let code = hooks::run_post_checkout(git, &created.root, commit).unwrap_or_else(|e| {
        ui::warn(&tr!(
            "post-checkout hook 未能执行: {e:#}",
            "could not run the post-checkout hook: {e:#}"
        ));
        1
    });
    Ok(Outcome::Done(code))
}

/// 新工作区检出的提交与分支。
fn find_created(repo: &Repo, trees: &[Worktree], dst: &Path) -> Result<Worktree> {
    use crate::git::cmd::capture_text;
    if let Some(w) = trees.iter().find(|w| canonical(&w.root) == dst) {
        if w.head.is_some() {
            return Ok(Worktree {
                root: dst.to_path_buf(),
                ..w.clone()
            });
        }
    }
    let ask = |args: &[&str]| capture_text(repo.git.at(dst).args(args));
    Ok(Worktree {
        root: dst.to_path_buf(),
        head: Some(ask(&["rev-parse", "HEAD"])?),
        branch: ask(&["symbolic-ref", "-q", "HEAD"]).ok(),
        bare: false,
    })
}

/// 登记阶段检查进展的间隔。
const REGISTRY_POLL: Duration = Duration::from_millis(5);
/// 收到中断后留给 git 自行收尾的时间，超过后转发终止信号。
const INTERRUPT_GRACE: Duration = Duration::from_secs(1);

/// 由原生 git 完成整个创建过程，返回退出码。
///
/// 只在登记阶段持有锁：之后的检出可能很久，期间运行的 hook 也可能要读取登记信息。
pub fn hand_over(git: &Git, cmd: &mut Command) -> Result<i32> {
    interrupt::install();
    let registering = Repo::from_user_context_unborn(git).ok().and_then(|repo| {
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
    let waiter = interrupt::Waiter::new(&child)?;
    if let Some((lock, repo, before)) = registering {
        let started = Instant::now();
        let unchanged = || {
            repo.registered()
                .iter()
                .all(|(name, at)| before.get(name) == Some(at))
        };
        while started.elapsed() < REGISTRY_WAIT
            && !interrupt::requested()
            && child.try_wait()?.is_none()
            && unchanged()
        {
            std::thread::sleep(REGISTRY_POLL);
        }
        drop(lock);
    }
    wait(&mut child, &waiter)
}

/// 阻塞到子进程退出，期间只会被信号唤醒。
fn wait(child: &mut Child, waiter: &interrupt::Waiter) -> Result<i32> {
    let mut limit = None;
    while !waiter.exited(limit) {
        if interrupt::requested() {
            if limit.is_some() {
                // 在终端按 Ctrl+C 时 git 也会收到信号；这里处理只有 cowwt 收到的情况。
                interrupt::terminate(child);
            }
            limit = Some(INTERRUPT_GRACE);
        }
    }
    Ok(exit_code(child.wait()?))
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
    reset_code: i32,
    adopted: usize,
    total: usize,
    source: Option<PathBuf>,
}

impl Checkout {
    fn summary(&self, started: Instant, manifest: &Manifest) -> String {
        let secs = started.elapsed().as_secs_f64();
        let caches = manifest.caches.summary();
        match &self.source {
            Some(src) if self.adopted > 0 => tr!(
                "写时复制 {}/{} 个文件，{caches}，用时 {secs:.2}s（来源 {}）",
                "{}/{} files copy-on-write, {caches}, {secs:.2}s (from {})",
                self.adopted,
                self.total,
                src.display()
            ),
            _ => tr!(
                "正常检出，{caches}，用时 {secs:.2}s",
                "normal checkout, {caches}, {secs:.2}s"
            ),
        }
    }
}

/// 一次创建过程的状态；中途失败时，回滚依据其中的清单判断哪些内容属于本次操作。
struct Work<'a> {
    repo: &'a Repo,
    cfg: &'a Config,
    trees: &'a [Worktree],
    created: &'a Worktree,
    quiet: bool,
    txn: Option<Txn>,
    manifest: Manifest,
}

impl Work<'_> {
    fn checkout(&mut self) -> Result<Checkout> {
        let (repo, dst) = (self.repo, &self.created.root);
        let commit = self.created.head.as_deref().unwrap_or_default();
        let warm = self.cfg.mode == Mode::Warm;
        // 无法建立暂存区时不加速，由 git 正常检出。
        match Txn::beside(repo, dst) {
            Ok(txn) => self.txn = Some(txn),
            Err(e) => ui::detail(&tr!(
                "无法建立暂存区，改为正常检出: {e:#}",
                "could not create a staging area, using a normal checkout: {e:#}"
            )),
        }
        let selected = self
            .txn
            .as_ref()
            .and_then(|_| donor::select(repo, self.trees, commit, dst, self.cfg, warm));
        let mut scan = None;
        if let Some(sel) = &selected {
            match tracked::scan(
                &repo.git,
                &sel.donor,
                repo.hash,
                Some(commit),
                &repo.state_dir(),
            ) {
                Ok(s) => scan = Some(s),
                Err(e) => fall_back(&e)?,
            }
        }
        if let (Some(sel), Some(scan)) = (&selected, &mut scan) {
            if let Err(e) = self.place_source(sel, scan) {
                // 已装入的内容没有登记进索引，git 会从头写出它们。
                fall_back(&e)?;
            }
        }

        let mut reset = repo.git.at(dst);
        reset.args(["reset", "--hard", "--no-recurse-submodules"]);
        if self.quiet {
            reset.arg("--quiet");
        }
        let out = Checkout {
            reset_code: exit_code(reset.status()?),
            adopted: self.manifest.adopted.len(),
            total: scan.as_ref().map_or(0, DonorScan::total),
            source: selected.as_ref().map(|s| s.donor.root.clone()),
        };
        if out.reset_code != 0 {
            return Ok(out);
        }
        self.manifest.checked_out = true;
        if let Some(txn) = &mut self.txn {
            txn.mark_usable()?;
        }
        interrupt::check()?;
        if warm {
            // 缓存只是锦上添花，任何失败都不影响已经检出好的工作区。
            if let Err(e) = self.bring_caches(selected.as_ref().zip(scan.as_ref())) {
                interrupt::check()?;
                ui::warn(&tr!(
                    "未能带入缓存: {e:#}",
                    "could not bring caches along: {e:#}"
                ));
            }
        }
        Ok(out)
    }

    /// 克隆源码并写好索引。
    fn place_source(&mut self, sel: &Selected, scan: &mut DonorScan) -> Result<()> {
        let (git, dst) = (&self.repo.git, &self.created.root);
        let git_dir = resolve_git_dir(dst)
            .with_context(|| pick("新工作区缺少 .git", "the new worktree has no .git"))?;
        let rules = Rules::read(
            git.at(dst),
            &self.repo.common_dir,
            &sel.donor.root,
            scan.index(),
        )?;
        // 这些情况下源文件不能代表目标应有的检出内容，仍可复用缓存，但源码交给 git。
        let special = git.overrides_checkout_config()
            || sel.donor.has_private_checkout_config()
            || checkout_config_in(&git_dir.join("config.worktree"))
            || rules.is_sparse();
        let Some(txn) = self.txn.as_mut().filter(|_| !special) else {
            return Ok(());
        };
        let adopted = tracked::place(
            git,
            &self.repo.state_dir(),
            scan,
            &sel.donor.root,
            txn,
            &Target {
                root: dst,
                git_dir: &git_dir,
                index: &git_dir.join("index"),
                rules: &rules,
                verify_content: self.cfg.verify == Verify::Content,
            },
        )?;
        self.manifest.adopted = adopted.into_iter().collect();
        Ok(())
    }

    fn bring_caches(&mut self, selected: Option<(&Selected, &DonorScan)>) -> Result<()> {
        let (repo, dst) = (self.repo, &self.created.root);
        let Some(txn) = &mut self.txn else {
            return Ok(());
        };
        let from = selected.map(|(sel, scan)| (&sel.donor, scan.unknown()));
        let here = repo.git.effective_cwd().ok();
        let (dirs, local) = sources(repo, self.trees, self.cfg, dst, here.as_deref(), from)?;
        let job = CacheJob {
            repo,
            cfg: self.cfg,
            dst,
            worktrees: &worktree_roots(self.trees),
            dirs,
            local,
        };
        place_caches(&job, txn, &mut repo.git.at(dst), &mut self.manifest.caches)?;
        mark_filled(dst);
        Ok(())
    }
}

fn fall_back(e: &anyhow::Error) -> Result<()> {
    interrupt::check()?;
    ui::detail(&tr!(
        "源码克隆未成功，改为正常检出: {e:#}",
        "could not clone the source files, using a normal checkout: {e:#}"
    ));
    Ok(())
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
