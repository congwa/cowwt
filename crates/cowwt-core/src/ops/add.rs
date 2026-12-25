//! `git worktree add` 的加速实现。
//!
//! 流程：git 创建空工作区 → 在旁边的私有目录里克隆源码、由 `git reset --hard` 收口、
//! 备好缓存 → 确认空工作区没有被别人用过 → 不覆盖地一次装入并写入索引 → 执行 post-checkout。
//! 分支、参数校验与最终内容全部由 git 决定。
//!
//! 装入之前目标里只有 `.git`，可以完整撤销；装入之后一律保留。全程只认最初创建的那个目录
//! 与它的登记，不按路径重新查找仓库。

use super::fill::worktree_roots;
use super::populate::{
    install_caches, prepare_caches, register_repo, sources, CacheJob, CacheReport,
};
use super::rollback::Rollback;
use crate::config::{Config, Mode, Verify};
use crate::evidence::Rules;
use crate::fs::{canonical, Anchor};
use crate::git::args::AddArgs;
use crate::git::cmd::exit_code;
use crate::git::donor::{self, checkout_config_in, Selected};
use crate::git::index::Index;
use crate::git::repo::{resolve_git_dir, REGISTRY_WAIT};
use crate::git::tracked::{self, DonorScan, Target};
use crate::git::{hooks, Git, Repo, Worktree};
use crate::sched::{self, quota};
use crate::txn::registration::{self, Registration};
use crate::txn::{self, refs, Txn};
use crate::{checkpoint, interrupt, ui};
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
    // 释放登记锁之前就要认定它，此后路径和名称被别人重新使用也能分辨。
    let dst = canonical(&dst);
    let bound = Anchor::open(&dst)
        .map_err(Into::into)
        .and_then(|dir| Ok((Registration::claim(&repo, &dst)?, dir)));
    drop(registering);
    let (mine, dir) = match bound {
        Ok(bound) => bound,
        Err(e) => {
            incomplete(&dst, &e);
            return Ok(Outcome::Failed(FATAL));
        }
    };
    let found = repo.worktrees().and_then(|trees| {
        let created = find_created(&repo, &trees, &dst, &mine)?;
        Ok((trees, created))
    });
    let (trees, created) = match found {
        Ok(found) => found,
        Err(e) => {
            incomplete(&dst, &e);
            mine.release();
            return Ok(Outcome::Failed(FATAL));
        }
    };

    let mut work = Work {
        repo: &repo,
        cfg: &cfg,
        trees: &trees,
        created: &created,
        quiet: parsed.quiet,
        mine: &mine,
        dir,
        txn: None,
        state: State::Preparing,
    };
    let result = work.create();
    let Work {
        dir, txn, state, ..
    } = work;
    let failed = match &result {
        Ok(done) => done.reset_code != 0,
        Err(_) => true,
    };
    if failed {
        let code = match &result {
            _ if interrupt::requested() => interrupt::EXIT_CODE,
            Ok(done) => done.reset_code,
            Err(_) => FATAL,
        };
        if let State::Preparing = state {
            // Windows 上句柄打开期间目录无法移动。
            drop(dir);
            let undone = rollback.run(&created, &mine, txn);
            mine.release();
            return match result {
                // 已经恢复原状，可以由原生 git 重新执行一遍。
                Err(e) if undone && !interrupt::requested() => Err(e),
                Err(e) => {
                    if !interrupt::requested() {
                        ui::warn(&format!("{e:#}"));
                    }
                    Ok(Outcome::Failed(code))
                }
                Ok(_) => Ok(Outcome::Failed(code)),
            };
        }
        // 已经开始写入目标，其中的内容不能再撤回。
        let e = result.err().unwrap_or_else(|| {
            anyhow::anyhow!(pick("git 没有完成检出", "git did not finish the checkout"))
        });
        incomplete(&dst, &e);
        mine.release();
        return Ok(Outcome::Failed(code));
    }
    let done = result?;
    if let Some(txn) = txn {
        txn.finish();
    }
    let still_there = done.in_place && dir.in_place() && mine.is_ours();
    let git_dir = mine.dir().to_path_buf();
    mine.release();
    if !parsed.quiet {
        ui::note(&done.summary(started));
    }
    // 卸载时据此清理仓库里的状态。
    if let Err(e) = register_repo(&repo) {
        ui::detail(&format!("{e:#}"));
    }
    // hook 可能运行很久，不能让后台去重一直等着它。
    drop(foreground);
    drop(active);
    if !still_there {
        ui::warn(&tr!(
            "{} 在创建期间被移走或删除，其余缓存没有带入，也没有执行 post-checkout hook",
            "{} was moved or removed in the meantime, so the remaining caches were not brought along and the post-checkout hook was not run",
            dst.display()
        ));
        return Ok(Outcome::Failed(1));
    }
    if interrupt::requested() {
        // 工作区已经完整，与 hook 执行期间被中断一样保留它。
        return Ok(Outcome::Done(interrupt::EXIT_CODE));
    }
    let commit = created.head.as_deref().unwrap_or_default();
    let site = hooks::Site {
        dir: &dir,
        git_dir: &git_dir,
    };
    // 工作区此时已经完整可用，hook 无法启动只影响退出码，不能再触发回滚或重试。
    let code = hooks::run_post_checkout(git, &site, commit).unwrap_or_else(|e| {
        ui::warn(&tr!(
            "post-checkout hook 未能执行: {e:#}",
            "could not run the post-checkout hook: {e:#}"
        ));
        1
    });
    Ok(Outcome::Done(code))
}

/// 与 git 遇到致命错误时的退出码一致。
const FATAL: i32 = 128;

fn incomplete(dst: &Path, e: &anyhow::Error) {
    ui::warn(&tr!(
        "{0} 没有创建完整，已保留: {e:#}\n可在其中运行 git reset --hard 补齐，或用 git worktree remove 删除",
        "{0} is incomplete and was kept: {e:#}\nrun git reset --hard in it to complete it, or remove it with git worktree remove",
        dst.display()
    ));
}

/// 新工作区检出的提交与分支。路径上此刻可能已是别人的工作区，因此以登记为准。
fn find_created(
    repo: &Repo,
    trees: &[Worktree],
    dst: &Path,
    mine: &Registration,
) -> Result<Worktree> {
    let (branch, detached) = mine.checked_out();
    let listed = trees
        .iter()
        .find(|w| w.branch == branch && canonical(&w.root) == dst)
        .and_then(|w| w.head.clone())
        .filter(|head| detached.as_ref().is_none_or(|d| d == head));
    let head = match listed {
        Some(head) => head,
        None => {
            let mut cmd = repo.git.at(mine.dir());
            cmd.env("GIT_DIR", mine.dir());
            crate::git::cmd::capture_text(cmd.args(["rev-parse", "HEAD"]))?
        }
    };
    Ok(Worktree {
        root: dst.to_path_buf(),
        head: Some(head),
        branch,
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

struct Created {
    reset_code: i32,
    adopted: usize,
    total: usize,
    source: Option<PathBuf>,
    caches: CacheReport,
    /// 装入期间目录一直在原处。
    in_place: bool,
}

impl Created {
    fn summary(&self, started: Instant) -> String {
        let secs = started.elapsed().as_secs_f64();
        let caches = self.caches.summary();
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

/// 决定失败时能否撤销。
enum State {
    /// 只写过私有目录。
    Preparing,
    /// 已经开始写入目标。
    Writing,
}

/// 一次创建过程的状态。
struct Work<'a> {
    repo: &'a Repo,
    cfg: &'a Config,
    trees: &'a [Worktree],
    created: &'a Worktree,
    quiet: bool,
    mine: &'a Registration,
    /// 本次创建的目录，写入只经过它。
    dir: Anchor,
    txn: Option<Txn>,
    state: State,
}

impl Work<'_> {
    fn create(&mut self) -> Result<Created> {
        match Txn::beside(self.repo, &self.created.root).and_then(|mut txn| {
            txn.claims(self.mine)?;
            let tree = txn.tree()?;
            Ok((txn, tree))
        }) {
            Ok((txn, tree)) => {
                self.txn = Some(txn);
                self.staged(&tree)
            }
            Err(e) => {
                interrupt::check()?;
                ui::detail(&tr!(
                    "无法建立暂存区，改为正常检出: {e:#}",
                    "could not create a staging area, using a normal checkout: {e:#}"
                ));
                self.directly()
            }
        }
    }

    fn reset(&self, mut cmd: Command) -> Result<i32> {
        cmd.args(["reset", "--hard", "--no-recurse-submodules"]);
        if self.quiet {
            cmd.arg("--quiet");
        }
        Ok(exit_code(cmd.status()?))
    }

    /// 没有暂存区时，由 git 直接在目标里检出，行为与原生命令相同。
    fn directly(&mut self) -> Result<Created> {
        let (root, git_dir) = (&self.created.root, self.mine.dir());
        drop(self.mine.begin(self.repo)?);
        let mut cmd = self
            .repo
            .git
            .detached(git_dir, root, &git_dir.join("index"));
        // 相对当前目录，而当前目录就是最初打开的那个。
        cmd.env("GIT_WORK_TREE", ".");
        #[cfg(unix)]
        self.dir.enter(&mut cmd)?;
        self.state = State::Writing;
        Ok(Created {
            reset_code: self.reset(cmd)?,
            adopted: 0,
            total: 0,
            source: None,
            caches: CacheReport::default(),
            in_place: true,
        })
    }

    /// 在私有目录 `tree` 里准备好一切，再一次装入目标。
    fn staged(&mut self, tree: &Path) -> Result<Created> {
        let (repo, dst) = (self.repo, &self.created.root);
        let txn = self.txn.as_mut().context("transaction")?;
        let commit = self.created.head.as_deref().unwrap_or_default();
        let warm = self.cfg.mode == Mode::Warm;
        let index = txn.stage().join("index");
        let selected = donor::select(repo, self.trees, commit, dst, self.cfg, warm);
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
        let mut adopted = 0;
        if let (Some(sel), Some(scan)) = (&selected, &mut scan) {
            let rules = Rules::read(
                repo.git.detached(self.mine.dir(), tree, &index),
                &repo.common_dir,
                dst,
                &sel.donor.root,
                scan.index(),
            );
            let placed = rules.and_then(|rules| {
                let target = Target {
                    tree,
                    git_dir: self.mine.dir(),
                    index: &index,
                    scratch: txn.stage().join("attributes"),
                    rules: &rules,
                    verify_content: self.cfg.verify == Verify::Content,
                };
                place_source(repo, sel, scan, &target)
            });
            match placed {
                Ok(n) => adopted = n,
                Err(e) => {
                    fall_back(&e)?;
                    txn.reset_tree()?;
                    txn::discard_staged(&index, Path::new(""))?;
                }
            }
        }

        // git 会在登记目录里写 ORIG_HEAD 与引用日志，名称若已归别人使用就不能再执行。
        self.mine.ensure_ours()?;
        // 过滤器里执行的 git 命令从这里找到新工作区，而不是外层的仓库。
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", self.mine.dir().display()),
        )?;
        let mut git = repo.git.detached(self.mine.dir(), tree, &index);
        // 这些格式与具体的目录或位置绑定，之后由 git 按用户的配置重新建立。
        for item in [
            "core.splitIndex=false",
            "core.untrackedCache=false",
            "core.fsmonitor=false",
        ] {
            git.args(["-c", item]);
        }
        let mut out = Created {
            reset_code: self.reset(git)?,
            adopted,
            total: scan.as_ref().map_or(0, DonorScan::total),
            source: selected.as_ref().map(|s| s.donor.root.clone()),
            caches: CacheReport::default(),
            in_place: true,
        };
        if out.reset_code != 0 {
            return Ok(out);
        }
        interrupt::check()?;

        // 缓存只是锦上添花，任何失败都不影响源码。
        let roots = worktree_roots(self.trees);
        let stage = self.txn.as_ref().context("transaction")?.stage();
        let mut caches = None;
        if warm {
            let from = selected.as_ref().zip(scan.as_ref());
            let from = from.map(|(sel, scan)| (&sel.donor, scan.unknown()));
            let here = repo.git.effective_cwd().ok();
            let prepared = sources(repo, self.trees, self.cfg, dst, here.as_deref(), from)
                .and_then(|(dirs, local)| {
                    let job = CacheJob {
                        repo,
                        cfg: self.cfg,
                        dst,
                        present: tree,
                        worktrees: &roots,
                        dirs,
                        local,
                    };
                    let mut check_ignore = repo.git.detached(self.mine.dir(), tree, &index);
                    let ready = prepare_caches(&job, stage, &mut check_ignore)?;
                    Ok((job, ready))
                });
            match prepared {
                Ok(found) => caches = Some(found),
                Err(e) => {
                    interrupt::check()?;
                    ui::warn(&tr!(
                        "未能带入缓存: {e:#}",
                        "could not bring caches along: {e:#}"
                    ));
                }
            }
        }

        let mut data = std::fs::read(&index)?;
        // 解析不了的格式原样写入，git 会自行核对内容。
        let mut parsed = match Index::parse(data.clone(), repo.hash) {
            Ok(parsed) => Some((tracked::Before::read(&parsed, tree)?, parsed)),
            Err(_) => None,
        };

        checkpoint::reach("add.installing");
        interrupt::check()?;
        let lock = self.mine.begin(repo)?;
        anyhow::ensure!(self.dir.in_place(), registration::gone());
        // 从这里开始只剩改名，不再响应中断：别人随时可能改动已经装入的内容，不能再撤回。
        let _shield = interrupt::shield();
        self.state = State::Writing;
        let merged = txn::merge(&self.dir, tree)?;
        checkpoint::reach("add.installed");
        for rel in &merged.occupied {
            ui::warn(&tr!(
                "{0} 已存在，保留原有内容",
                "{0} already exists and was left as it is",
                rel.display()
            ));
        }
        if let Some((before, parsed)) = &mut parsed {
            tracked::reconcile(parsed, self.dir.path(), before, &merged.renamed)?;
            data = parsed.patched();
        }
        checkpoint::reach("add.indexing");
        lock.commit(&data, &index)?;
        if let Some(txn) = &mut self.txn {
            txn.mark_usable()?;
        }

        out.in_place = self.dir.in_place();
        if let Some((job, ready)) = caches.filter(|_| out.in_place) {
            out.in_place = install_caches(&job, ready, &self.dir, &mut out.caches)?;
            if out.in_place {
                mark_filled(self.mine.dir());
            }
        }
        Ok(out)
    }
}

/// 把可信的源文件克隆进私有目录并写好索引，返回采纳的文件数。
fn place_source(
    repo: &Repo,
    sel: &Selected,
    scan: &mut DonorScan,
    target: &Target,
) -> Result<usize> {
    // 这些情况下源文件不能代表目标应有的检出内容，仍可复用缓存，但源码交给 git。
    let special = repo.git.overrides_checkout_config()
        || sel.donor.has_private_checkout_config()
        || checkout_config_in(&target.git_dir.join("config.worktree"))
        || target.rules.needs_checkout();
    if special {
        return Ok(0);
    }
    tracked::place(&repo.git, &repo.state_dir(), scan, &sel.donor.root, target)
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

/// `git_dir` 是工作区私有的 git 目录。
pub fn mark_filled(git_dir: &Path) {
    let _ = std::fs::write(git_dir.join(FILLED_MARKER), b"");
}

/// 缓存就位时间；没有经过 cowwt 的工作区退而使用其创建时间。
pub fn filled_at(worktree: &Path) -> Option<std::time::SystemTime> {
    let dir = resolve_git_dir(worktree)?;
    [dir.join(FILLED_MARKER), worktree.join(".git")]
        .iter()
        .find_map(|p| p.metadata().ok()?.modified().ok())
}
