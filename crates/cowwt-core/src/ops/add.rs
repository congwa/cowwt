//! `git worktree add` 的加速实现。
//!
//! 流程：git 创建空工作区 → 在旁边的私有目录里克隆源码、由 `git read-tree` 收口、
//! 备好缓存 → 确认空工作区没有被别人用过 → 不覆盖地一次装入并写入索引 → 执行 post-checkout。
//! 分支、参数校验与最终内容全部由 git 决定。
//!
//! 装入之前可以完整撤销，装入之后一律保留。自定义过滤器要看到已经检出的文件，因此执行期间
//! 会按索引的顺序提前装入一部分；这些文件的身份都有记录，仍然可以撤销。全程只认最初创建的那个目录
//! 与它的登记，不按路径重新查找仓库。
//!
//! 登记之后不再写任何引用：用户可能已经在新工作区里提交，分支只能由 git 登记时改动一次。

use super::fill::{bring, locals, release_unless_mounted, Existing};
use super::gather::{gather, Maker};
use super::rollback::{Placed, Rollback};
use crate::capture::{collect, local, Copy, Order, Place};
use crate::commit::worktree::{install_caches, CacheReport, Site};
use crate::compose::{settle, write_index, Ready};
use crate::config::{Config, Mode, Verify};
use crate::facts::fit::Judge;
use crate::facts::{Goal, Table};
use crate::fs::{canonical, installs_exclusively, unique_sibling, Anchor, Stat};
use crate::git::args::AddArgs;
use crate::git::cmd::{capture, exit_code, plain_index, speaks_english};
use crate::git::filters::{Filters, Runner};
use crate::git::index::Index;
use crate::git::repo::REGISTRY_WAIT;
use crate::git::tracked::{self, local_path};
use crate::git::{hooks, Git, Repo, Worktree};
use crate::repos::register_repo;
use crate::sched::{self, quota};
use crate::txn::registration::{self, Registration};
use crate::txn::{self, Txn};
use crate::{checkpoint, interrupt, ui};
use anyhow::{Context, Result};
use cowwt_decide::Intent;
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::cell::{Cell, RefCell};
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

    // 这样的卷上既不能不覆盖地装入文件，也分不清哪些文件是系统自己添上的，交给 git。
    let dst = git.effective_cwd()?.join(&parsed.path);
    if !installs_exclusively(&dst) || !installs_exclusively(&repo.common_dir) {
        ui::detail(pick(
            "所在的卷不支持不覆盖的改名，由 git 正常检出",
            "this volume cannot rename without overwriting, so git checks out normally",
        ));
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
    let rollback = Rollback {
        repo: &repo,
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
        .map_err(anyhow::Error::from)
        .and_then(|dir| Ok((Registration::claim(&repo, &dst)?, dir)));
    drop(registering);
    let (mine, dir) = match bound {
        Ok(bound) => bound,
        Err(e) => {
            // 说不清它属于谁，任何登记都不能动。
            ui::warn(&tr!(
                "{0} 没有创建完整，已保留，也没有注销任何登记: {e:#}\n请先查看其中的内容和 git worktree list，再决定如何处理",
                "{0} is incomplete and was kept, and no registration was removed: {e:#}\ncheck its content and git worktree list before you decide what to do with it",
                dst.display()
            ));
            return Ok(Outcome::Failed(if interrupt::requested() {
                interrupt::EXIT_CODE
            } else {
                FATAL
            }));
        }
    };
    let trees = match repo.worktrees() {
        Ok(trees) => trees,
        Err(e) => {
            incomplete(&repo, &dst, &mine, &e);
            mine.release();
            return Ok(Outcome::Failed(FATAL));
        }
    };
    // 路径上此刻可能已是别人的工作区，因此以登记为准。
    let created = Worktree {
        root: dst.clone(),
        head: Some(mine.commit().to_owned()),
        branch: mine.branch(),
        bare: false,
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
        state: Cell::new(State::Preparing),
        placed: RefCell::default(),
    };
    let result = work.create();
    let Work {
        dir,
        txn,
        state,
        placed,
        ..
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
        if let State::Preparing | State::Filtering = state.get() {
            // Windows 上句柄打开期间目录无法移动。
            drop(dir);
            rollback.run(&created, &mine, txn, placed.into_inner());
            mine.release();
            if let Err(e) = result {
                if !interrupt::requested() {
                    ui::warn(&format!("{e:#}"));
                }
            }
            return Ok(Outcome::Failed(code));
        }
        // 已经开始写入目标，其中的内容不能再撤回。
        let e = result.err().unwrap_or_else(|| {
            anyhow::anyhow!(pick("git 没有完成检出", "git did not finish the checkout"))
        });
        incomplete(&repo, &dst, &mine, &e);
        mine.release();
        return Ok(Outcome::Failed(code));
    }
    let done = result?;
    if let Some(txn) = txn {
        txn.finish();
    }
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
    checkpoint::reach("add.finishing");
    let unchanged =
        || dir.in_place() && mine.is_linked() && mine.same_head(&repo).is_ok_and(|same| same);
    let changed = || {
        ui::warn(&tr!(
            "{} 在创建期间被移走、换掉，或者被提交、切换到了别的版本；其余缓存没有带入，也没有执行 post-checkout hook",
            "{} was moved, replaced or switched to another commit in the meantime, so the remaining caches were not brought along and the post-checkout hook was not run",
            dst.display()
        ));
        Ok(Outcome::Failed(1))
    };
    if !done.intact || !unchanged() {
        mine.release();
        return changed();
    }
    if interrupt::requested() {
        // 工作区已经完整，与 hook 执行期间被中断一样保留它。
        mine.release();
        return Ok(Outcome::Done(interrupt::EXIT_CODE));
    }
    let commit = created.head.as_deref().unwrap_or_default();
    let site = hooks::Site {
        dir: &dir,
        git_dir: mine.dir(),
    };
    // hook 会收到提交 ID，因此在执行它的前一刻再核对一次；标记也留到此时，hook 不应看到它。
    let ready = || {
        let still = unchanged();
        mine.release();
        still
    };
    // 工作区此时已经完整可用，hook 无法启动只影响退出码，不能再触发回滚或重试。
    let ran = hooks::run_post_checkout(git, &site, commit, &ready);
    mine.release();
    match ran {
        Ok(Some(code)) => Ok(Outcome::Done(code)),
        Ok(None) => changed(),
        Err(e) => {
            ui::warn(&tr!(
                "post-checkout hook 未能执行: {e:#}",
                "could not run the post-checkout hook: {e:#}"
            ));
            Ok(Outcome::Done(1))
        }
    }
}

/// 把路径原样写入 git 的指针文件。
fn write_path(file: &Path, path: &Path) -> std::io::Result<()> {
    let mut data = path.as_os_str().as_encoded_bytes().to_vec();
    data.push(b'\n');
    std::fs::write(file, data)
}

/// 与 git 遇到致命错误时的退出码一致。
const FATAL: i32 = 128;

fn incomplete(repo: &Repo, dst: &Path, mine: &Registration, e: &anyhow::Error) {
    ui::warn(&tr!(
        "{0} 没有创建完整，已保留: {e:#}\n{1}",
        "{0} is incomplete and was kept: {e:#}\n{1}",
        dst.display(),
        registration::advice(repo, mine.dir())
    ));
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
    /// 装入期间它一直是原处的那个工作区，检出的提交也没有变过。
    intact: bool,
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
#[derive(Clone, Copy)]
enum State {
    /// 只写过私有目录。
    Preparing,
    /// 正在执行自定义过滤器，提前装入的文件都有记录。
    Filtering,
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
    state: Cell<State>,
    /// 执行过滤器期间失败时，已经装入目标的文件。
    placed: RefCell<Option<Placed>>,
}

impl Work<'_> {
    fn create(&mut self) -> Result<Created> {
        let staged = Txn::beside(self.repo, &self.created.root)
            .and_then(|mut txn| {
                txn.claims(self.mine)?;
                let tree = txn.tree()?;
                Ok((txn, tree))
            })
            .and_then(|(txn, tree)| {
                self.txn = Some(txn);
                self.staged(&tree)
            });
        let e = match staged {
            Err(e) if matches!(self.state.get(), State::Preparing) => e,
            other => return other,
        };
        interrupt::check()?;
        // 目标还是空的，而且没有人用过，可以由 git 直接检出。
        let untouched =
            self.intact() && self.mine.used(self.repo).is_ok_and(|used| used.is_empty());
        if !untouched {
            return Err(e);
        }
        ui::detail(&tr!(
            "加速未成功，改为正常检出: {e:#}",
            "acceleration failed, using a normal checkout: {e:#}"
        ));
        self.directly()
    }

    /// 原处仍是本次创建的工作区。
    fn intact(&self) -> bool {
        self.dir.in_place() && self.mine.is_linked()
    }

    /// 源码与索引已经齐全，此后被终止也不需要提醒用户检查。
    fn mark_usable(&self) -> Result<()> {
        self.txn.as_ref().map_or(Ok(()), Txn::mark_usable)
    }

    /// 用 `git read-tree` 检出 `commit`，返回退出码。它不改动任何引用：`git reset` 会把
    /// 分支写回开始时的提交，抹掉用户在此期间的提交。
    fn check_out(&self, mut cmd: Command, how: &[&str]) -> Result<i32> {
        cmd.arg("read-tree").args(how);
        if !self.quiet && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            cmd.arg("-v");
        }
        cmd.args(["-u", "--no-recurse-submodules", self.mine.commit()]);
        Ok(exit_code(cmd.status()?))
    }

    /// 输出原生命令在检出之后的那一行提示。
    ///
    /// 它是本地化的，不是英文环境时让 git 在隔离的 git 目录里自己说出来：`HEAD` 直接
    /// 指向提交，稀疏规则排除全部文件，不会写到别处。
    fn announce(&self) {
        if self.quiet {
            return;
        }
        let repo = self.repo;
        let own = self.txn.as_ref().map(|t| t.stage().join("announce"));
        let dir = own.unwrap_or_else(|| {
            let id = unique_sibling(Path::new("announce"));
            repo.state_dir().join(id)
        });
        let line: Result<Vec<u8>> = (|| {
            anyhow::ensure!(!speaks_english(), "the message is known");
            let tree = dir.join("tree");
            std::fs::create_dir_all(&tree)?;
            std::fs::create_dir_all(dir.join("info"))?;
            std::fs::write(dir.join("HEAD"), format!("{}\n", self.mine.commit()))?;
            write_path(&dir.join("commondir"), &repo.common_dir)?;
            std::fs::write(dir.join("info/sparse-checkout"), "!/*\n")?;
            let mut cmd = repo.git.detached(&dir, &tree, &dir.join("index"));
            for item in [
                "core.sparseCheckout=true",
                "core.sparseCheckoutCone=false",
                "core.fsmonitor=false",
                "core.hooksPath=/dev/null",
            ] {
                cmd.args(["-c", item]);
            }
            let said = capture(cmd.args(["reset", "--hard", "--no-recurse-submodules"]))?;
            // 使用 reftable 的仓库不支持这样的目录，此时没有输出。
            anyhow::ensure!(!said.is_empty(), "no message");
            Ok(said)
        })()
        .or_else(|_: anyhow::Error| {
            let mut cmd = repo.git_cmd();
            cmd.args(["log", "-1", "-s", "--no-show-signature", "--no-color"]);
            let said = capture(cmd.args(["--format=HEAD is now at %h %s", self.mine.commit()]))?;
            // 没有标题的提交，后面也没有空格。
            Ok(match said.strip_suffix(b" \n") {
                Some(head) => [head, b"\n"].concat(),
                None => said,
            })
        });
        let _ = txn::discard_staged(&dir, Path::new(""));
        if let Ok(line) = line {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &line);
        }
    }

    /// 由 git 直接在目标里检出。与原生命令的区别只在于不覆盖已有的文件。
    fn directly(&mut self) -> Result<Created> {
        let lock = self.mine.begin(self.repo)?;
        let index = self.mine.draft_index();
        let root = &self.created.root;
        let mut cmd = self.repo.git.detached(self.mine.dir(), root, &index);
        Filters::read(self.repo.git.detached(self.mine.dir(), root, &index))?
            .conceal_index(&mut cmd);
        // 相对当前目录，而当前目录就是最初打开的那个。
        cmd.env("GIT_WORK_TREE", ".");
        #[cfg(unix)]
        self.dir.enter(&mut cmd)?;
        self.state.set(State::Writing);
        let mut out = Created {
            reset_code: self.check_out(cmd, &["-m"])?,
            adopted: 0,
            total: 0,
            source: None,
            caches: CacheReport::default(),
            intact: true,
        };
        if out.reset_code != 0 {
            return Ok(out);
        }
        lock.commit(&std::fs::read(&index)?, &index)?;
        drop(lock);
        self.mark_usable()?;
        self.announce();
        out.intact = self.intact() && self.mine.same_head(self.repo)?;
        if out.intact && self.txn.is_some() && self.cfg.mode == Mode::Warm {
            self.bring_caches(&mut out)?;
        }
        Ok(out)
    }

    /// 源码已经由 git 直接写在目标里，只带入缓存。它只是锦上添花，失败不影响源码。
    fn bring_caches(&self, out: &mut Created) -> Result<()> {
        let here = self.repo.git.effective_cwd().ok();
        // 暂存区里可能还有加速未成功时留下的副本。
        let stage = self.txn.as_ref().context("transaction")?.stage();
        let stage = stage.join("fill");
        if let Err(e) = std::fs::create_dir(&stage) {
            return no_caches(&e.into());
        }
        let existing = Existing {
            repo: self.repo,
            cfg: self.cfg,
            trees: self.trees,
            tree: self.created,
            git_dir: self.mine.dir(),
            stage: &stage,
            here: here.as_deref(),
        };
        match bring(&existing) {
            Ok(brought) => {
                out.caches.local_root = brought.local_root;
                self.install_caches(brought.ready, out)?;
                drop(brought.table);
                Ok(())
            }
            Err(e) => no_caches(&e),
        }
    }

    /// 装入备好的缓存。是否被忽略以目标里此刻的规则文件为准。
    fn install_caches(&self, ready: Vec<Ready>, out: &mut Created) -> Result<()> {
        if !out.intact {
            return Ok(());
        }
        let git_dir = self.mine.dir();
        let index = git_dir.join("index");
        let dst = &self.created.root;
        let site = Site {
            repo: self.repo,
            cfg: self.cfg,
            dst,
            git_dir,
            index: &index,
            target: &self.dir,
            // 切换到别的提交之后，忽略规则也不再是核对过的那一份。
            intact: &|| self.intact() && self.mine.same_head(self.repo).is_ok_and(|same| same),
            ask: &|| self.repo.git.detached(git_dir, dst, &index),
        };
        out.intact = install_caches(&site, ready, &mut out.caches)?;
        Ok(())
    }

    /// 在检出目录里执行 git，`index` 是它的索引。
    fn plain(&self, tree: &Path, index: &Path) -> Command {
        let mut git = self.repo.git.detached(self.mine.dir(), tree, index);
        plain_index(&mut git);
        git
    }

    /// 在私有目录 `tree` 里准备好一切，再一次装入目标。
    fn staged(&mut self, tree: &Path) -> Result<Created> {
        let (repo, dst) = (self.repo, &self.created.root);
        let warm = self.cfg.mode == Mode::Warm;
        let here = repo.git.effective_cwd().ok();
        let txn = self.txn.as_ref().context("transaction")?;
        std::fs::create_dir_all(repo.state_dir())?;
        let goal = Goal {
            commit: self.mine.commit(),
            place: txn.stage(),
            itself: Some(dst),
            only: None,
            rebuilding: false,
            caches: warm,
        };
        let mut table = Table::observe(repo, self.cfg, self.trees, goal)?;
        let mut stager = Stager {
            work: self,
            txn,
            tree,
            active: 0,
            local_root: local::root(self.trees, self.cfg, dst, here.as_deref()).filter(|_| warm),
        };
        let gathered = gather(&mut table, Intent::Create, &mut stager).and_then(|(_, made)| {
            Ok(match made {
                Some(made) => {
                    stager.activate(made.nth)?;
                    let tree = made.copy.tree.as_ref();
                    let counts = tree.map_or((0, 0), |t| (t.adopted, t.listing.total()));
                    (made.part, counts, Some(made.copy.root))
                }
                None => {
                    let mut part = stager.part(0)?;
                    stager.write_rest(&mut table, None, &mut part)?;
                    (part, (0, 0), None)
                }
            })
        });
        let mut out = Created {
            reset_code: 0,
            adopted: 0,
            total: 0,
            source: None,
            caches: CacheReport {
                local_root: stager.local_root,
                ..CacheReport::default()
            },
            intact: true,
        };
        let part = match gathered {
            Ok((part, counts, source)) => {
                (out.adopted, out.total) = counts;
                out.source = source;
                part
            }
            Err(e) => match e.downcast::<GitFailed>() {
                Ok(GitFailed(code)) => {
                    out.reset_code = code;
                    return Ok(out);
                }
                Err(e) => return Err(e),
            },
        };
        interrupt::check()?;
        let Part {
            index,
            filters,
            ready,
            parsed,
            ..
        } = part;
        release_unless_mounted(&mut table, &ready);

        let mut data = std::fs::read(&index)?;
        // 解析不了的格式原样写入，git 会自行核对内容。
        let mut known = match parsed.context("index")? {
            Ok(index) => Some(Placed {
                before: tracked::Before::read(&index, tree, filters.ignores_ctime)?,
                index,
                merged: txn::Merged::default(),
            }),
            // 要逐个执行过滤器就必须读懂索引，否则由 git 从头检出。
            Err(e) if !filters.is_empty() => return Err(e),
            Err(_) => None,
        };
        let filtered = match &mut known {
            Some(p) if !filters.is_empty() => {
                let found = filters.select(self.plain(tree, &index), &p.index, tree)?;
                if !found.is_empty() {
                    // 装入一部分之后仍可能要撤销，那时必须认得出别人的改动。
                    p.before = tracked::Before::exact(&p.index, tree)?;
                }
                found
            }
            _ => Vec::new(),
        };

        checkpoint::reach("add.installing");
        interrupt::check()?;
        let lock = self.mine.begin(repo)?;
        anyhow::ensure!(self.intact(), registration::gone());
        if !filtered.is_empty() {
            let mut placed = known.take().context("index")?;
            self.state.set(State::Filtering);
            let done = self.run_filters(&filters, &filtered, tree, &index, &mut placed);
            if !matches!(done, Ok(0)) {
                *self.placed.borrow_mut() = Some(placed);
                out.reset_code = done?;
                return Ok(out);
            }
            known = Some(placed);
        }
        // 从这里开始只剩改名，不再响应中断：别人随时可能改动已经装入的内容，不能再撤回。
        let _shield = interrupt::shield();
        self.state.set(State::Writing);
        let mut unknown = txn::Merged::default();
        let merged = known.as_mut().map_or(&mut unknown, |k| &mut k.merged);
        txn::merge(&self.dir, tree, merged)?;
        checkpoint::reach("add.installed");
        for rel in &merged.occupied {
            ui::warn(&tr!(
                "{0} 已存在，保留原有内容",
                "{0} already exists and was left as it is",
                rel.display()
            ));
        }
        if let Some(k) = &mut known {
            let root = self.dir.path();
            tracked::reconcile(&mut k.index, root, &mut k.before, &k.merged.renamed)?;
            data = k.index.patched();
        }
        checkpoint::reach("add.indexing");
        lock.commit(&data, &index)?;
        // 核对与写入之间仍可能有改动。在此之后的，与原生检出完成之后的改动没有区别。
        if let Some(k) = &mut known {
            if k.before.recheck(&mut k.index, self.dir.path())? {
                lock.commit(&k.index.patched(), &index)?;
            }
        }
        drop(lock);
        self.mark_usable()?;
        self.announce();
        out.intact = self.intact() && self.mine.same_head(repo)?;
        self.install_caches(ready, &mut out)?;
        drop(table);
        Ok(out)
    }
}

impl Work<'_> {
    /// 按索引的顺序逐个执行过滤器，返回第一个不为零的退出码。
    ///
    /// 与原生检出时一样，每个过滤器执行时，排在它前面的文件都已在目标里，后面的还没有。
    fn run_filters(
        &self,
        filters: &Filters,
        list: &[usize],
        tree: &Path,
        index: &Path,
        placed: &mut Placed,
    ) -> Result<i32> {
        let git = &self.repo.git;
        let ask = || git.detached(self.mine.dir(), self.dir.path(), index);
        let mut runner = Runner::new(filters, &ask, &placed.index, tree, &self.dir);
        let mut next = 0;
        for &i in list {
            let merged = &mut placed.merged;
            txn::place(&self.dir, tree, &placed.index, next..i, merged)?;
            next = i;
            // 原生检出时，执行过滤器之前已经建好文件所在的目录。
            let rel = local_path(&placed.index.entries[i].path);
            txn::make_parents(&self.dir, &rel, merged)?;
            let code = runner.run(&placed.index, i)?;
            if code != 0 {
                return Ok(code);
            }
            interrupt::check()?;
            // 过滤器可能执行很久，继续写入之前要重新确认。
            anyhow::ensure!(self.intact(), registration::gone());
            let id = placed.before.note(tree, &rel)?;
            placed.index.adopt(i, &Stat::from(&id));
        }
        runner.finish()?;
        Ok(0)
    }
}

/// git 没有完成检出，附退出码。它已经自己说明了原因。
#[derive(Debug)]
struct GitFailed(i32);

impl std::fmt::Display for GitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(pick("git 没有完成检出", "git did not finish the checkout"))
    }
}

impl std::error::Error for GitFailed {}

/// 每份副本各自的内容。
struct Part {
    /// 只归它使用的暂存目录。
    stage: PathBuf,
    index: PathBuf,
    filters: Filters,
    ready: Vec<Ready>,
    /// 源码全部写出之后的索引。
    parsed: Option<Result<Index>>,
}

/// 在检出目录里采集与合成。检出目录与目标处在同一级，只有一个，所以两份副本轮流使用它。
struct Stager<'w, 'a> {
    work: &'w Work<'a>,
    txn: &'w Txn,
    tree: &'w Path,
    /// 检出目录里现在是第几份副本。
    active: usize,
    local_root: Option<PathBuf>,
}

impl Stager<'_, '_> {
    fn activate(&mut self, nth: usize) -> Result<()> {
        if self.active != nth {
            self.txn.swap_tree(self.active, nth)?;
            self.active = nth;
        }
        Ok(())
    }

    fn part(&self, nth: usize) -> Result<Part> {
        let stage = self.txn.stage().join(format!("copy-{nth}"));
        std::fs::create_dir(&stage)?;
        Ok(Part {
            index: stage.join("index"),
            stage,
            filters: Filters::default(),
            ready: Vec::new(),
            parsed: None,
        })
    }

    /// 由 git 写出其余文件，再备好缓存。返回没能备好的缓存。
    fn write_rest(
        &self,
        table: &mut Table,
        copy: Option<&mut Copy>,
        part: &mut Part,
    ) -> Result<Vec<String>> {
        let (work, tree, index) = (self.work, self.tree, &part.index);
        let (repo, mine) = (work.repo, work.mine);
        // 名称若已归别人使用，其中的配置与 HEAD 就不再对应本次创建的工作区。
        mine.ensure_ours()?;
        if let Some(copy) = &copy {
            write_index(copy, index)?;
        }
        // 过滤器里执行的 git 命令从这里找到新工作区，而不是外层的仓库。
        let pointer = format!("gitdir: {}\n", mine.dir().display());
        std::fs::write(tree.join(".git"), pointer)?;
        let source = copy.as_ref().and_then(|c| c.tree.as_ref());
        if !source.is_some_and(|t| t.simple) {
            part.filters = Filters::read(work.plain(tree, index))?;
        }
        let mut git = work.plain(tree, index);
        part.filters.disable(&mut git)?;
        let code = work.check_out(git, &["--reset"])?;
        if code != 0 {
            return Err(GitFailed(code).into());
        }
        interrupt::check()?;
        if copy.is_none() {
            // 没有采集时不会经过采集里的这一处。
            checkpoint::reach("add.caching");
        }
        let parsed = part
            .parsed
            .insert(Index::parse(std::fs::read(index)?, repo.hash));
        if !table.wants_caches() {
            return Ok(Vec::new());
        }
        let locals = locals(
            repo,
            work.cfg,
            work.trees,
            self.local_root.as_deref(),
            copy.as_deref(),
            &part.stage,
            &work.created.root,
        );
        let names = |copy: &Copy| copy.caches.iter().map(|c| c.rel.clone()).collect();
        let all: Vec<String> = copy.as_deref().map(names).unwrap_or_default();
        let settled = match parsed {
            Ok(parsed) => {
                let judge = Judge {
                    ask: &|| repo.git.detached(mine.dir(), tree, index),
                    index: parsed,
                    present: Some(tree),
                    cfg: work.cfg,
                };
                settle(table, copy, locals, &judge)
            }
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        };
        match settled {
            Ok(made) => {
                part.ready = made.ready;
                Ok(made.dropped)
            }
            Err(e) => {
                no_caches(&e)?;
                Ok(all)
            }
        }
    }
}

impl Maker for Stager<'_, '_> {
    type Part = Part;

    fn capture(&mut self, table: &Table, source: usize, nth: usize) -> Result<(Copy, Part)> {
        self.activate(nth)?;
        let part = self.part(nth)?;
        let (work, git) = (self.work, &self.work.repo.git);
        let order = Order {
            stage: &part.stage,
            dst: &work.created.root,
            place: Some(Place {
                tree: self.tree,
                git_dir: work.mine.dir(),
                home: &work.created.root,
                ask: &|| git.detached(work.mine.dir(), self.tree, &part.index),
                verify_content: work.cfg.verify == Verify::Content,
            }),
            registered: None,
        };
        let copy = collect(table, source, &order)?;
        Ok((copy, part))
    }

    /// 平常等合成时一并得到答案，不为此多启动 git；要重新决定时才提前问清楚。
    fn judge(&mut self, table: &mut Table, short: bool) -> Result<()> {
        if short {
            table.resolve_fits()?;
        }
        Ok(())
    }

    fn compose(
        &mut self,
        table: &mut Table,
        copy: &mut Copy,
        part: &mut Part,
        nth: usize,
    ) -> Result<Vec<String>> {
        self.activate(nth)?;
        self.write_rest(table, Some(copy), part)
    }
}

/// 没能带入缓存不影响源码。
fn no_caches(e: &anyhow::Error) -> Result<()> {
    interrupt::check()?;
    ui::detail(&tr!(
        "未能带入缓存: {e:#}",
        "could not bring caches along: {e:#}"
    ));
    Ok(())
}
