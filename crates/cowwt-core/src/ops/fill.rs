//! 只补齐缓存：用于已经由原生 git 检出好的工作区（post-checkout 兜底、编辑器的初始化脚本）。

use super::add::config_root;
use super::gather::{gather, Maker};
use crate::capture::{collect, local, source, Copy, Order};
use crate::commit::worktree::{install_caches, Site};
use crate::compose::{settle, How, Ready};
use crate::config::{Config, Mode};
use crate::facts::fit::Judge;
use crate::facts::{Donor, Goal, Table};
use crate::fs::{canonical, installs_exclusively, Anchor, FileId};
use crate::git::index::Index;
use crate::git::repo::resolve_git_dir;
use crate::git::{Git, Repo, Worktree};
use crate::sched::{self, quota};
use crate::txn::{self, Txn};
use crate::{interrupt, ui};
use anyhow::{Context, Result};
use cowwt_decide::Intent;
use cowwt_git_shim::lang::pick;
use std::path::{Path, PathBuf};

pub use crate::commit::worktree::CacheReport;

pub fn worktree_roots(trees: &[Worktree]) -> Vec<PathBuf> {
    trees.iter().map(|w| w.root.clone()).collect()
}

/// 源码已经由 git 写出的工作区。
pub(super) struct Existing<'a> {
    pub repo: &'a Repo,
    pub cfg: &'a Config,
    pub trees: &'a [Worktree],
    pub tree: &'a Worktree,
    /// 它私有的 git 目录。
    pub git_dir: &'a Path,
    pub stage: &'a Path,
    /// 用户创建它时所在的目录，不清楚时为 `None`。
    pub here: Option<&'a Path>,
}

struct Filler<'a> {
    of: &'a Existing<'a>,
    index: Index,
    local_root: Option<PathBuf>,
    /// 登记建立的时间，早于检出的每一个文件。
    registered: i64,
}

impl Filler<'_> {
    /// 只归第 `nth` 份副本使用的暂存目录，单个文件也放在里面：两份副本里的会同名。
    fn stage(&self, nth: usize) -> PathBuf {
        self.of.stage.join(format!("copy-{nth}"))
    }

    fn judge<T>(&self, then: impl FnOnce(&Judge) -> Result<T>) -> Result<T> {
        let (of, root) = (self.of, &self.of.tree.root);
        let index = of.git_dir.join("index");
        let ask = || of.repo.git.detached(of.git_dir, root, &index);
        then(&Judge {
            ask: &ask,
            index: &self.index,
            present: Some(root),
            cfg: of.cfg,
        })
    }

    fn settle(
        &self,
        table: &mut Table,
        copy: Option<&mut Copy>,
        stage: &Path,
    ) -> Result<(Vec<Ready>, Vec<String>)> {
        let of = self.of;
        let locals = locals(
            of.repo,
            of.cfg,
            of.trees,
            self.local_root.as_deref(),
            copy.as_deref(),
            stage,
            &of.tree.root,
        );
        let made = self.judge(|judge| settle(table, copy, locals, judge))?;
        Ok((made.ready, made.dropped))
    }
}

/// 备好单个文件。来源恰好是同一个工作区时不必再列一次。
pub(super) fn locals(
    repo: &Repo,
    cfg: &Config,
    trees: &[Worktree],
    root: Option<&Path>,
    copy: Option<&Copy>,
    stage: &Path,
    dst: &Path,
) -> Vec<local::Local> {
    let Some(root) = root else {
        return Vec::new();
    };
    let listed;
    let unknown = match copy.filter(|c| c.root == root && !c.unknown.is_empty()) {
        Some(copy) => &copy.unknown,
        None => match local::list(repo, trees, root) {
            Ok(found) => {
                listed = found;
                &listed
            }
            Err(e) => {
                ui::detail(&format!("{e:#}"));
                return Vec::new();
            }
        },
    };
    local::take(cfg, root, unknown, stage, dst)
}

impl Maker for Filler<'_> {
    type Part = Vec<Ready>;

    fn capture(&mut self, table: &Table, source: usize, nth: usize) -> Result<(Copy, Vec<Ready>)> {
        let stage = self.stage(nth);
        std::fs::create_dir(&stage)?;
        let order = Order {
            stage: &stage,
            dst: &self.of.tree.root,
            place: None,
            registered: Some(self.registered),
        };
        Ok((collect(table, source, &order)?, Vec::new()))
    }

    fn judge(&mut self, table: &mut Table, _short: bool) -> Result<()> {
        Self::judge(self, |judge| {
            table.resolve_fits_by(|items| judge.fits(items))
        })
    }

    fn compose(
        &mut self,
        table: &mut Table,
        copy: &mut Copy,
        ready: &mut Vec<Ready>,
        nth: usize,
    ) -> Result<Vec<String>> {
        let (made, dropped) = self.settle(table, Some(copy), &self.stage(nth))?;
        *ready = made;
        Ok(dropped)
    }
}

/// 备好的缓存与单个文件，以及装入之前要一直持有的内容。
pub(super) struct Brought<'a> {
    pub ready: Vec<Ready>,
    pub local_root: Option<PathBuf>,
    /// 叠加挂载登记完成之前，热基线的那一代不能被清理。
    pub table: Table<'a>,
}

/// 给已经检出好的工作区备好缓存，不改动它。
pub(super) fn bring<'a>(of: &'a Existing<'a>) -> Result<Brought<'a>> {
    let (repo, cfg, root) = (of.repo, of.cfg, &of.tree.root);
    let commit = of.tree.head.as_deref().unwrap_or_default();
    let donor = Donor::from_worktree(of.tree).context("no usable index")?;
    std::fs::create_dir_all(repo.state_dir())?;
    let mut filler = Filler {
        of,
        index: source::read_index(&repo.git, &donor, repo.hash, &repo.state_dir())?,
        local_root: local::root(of.trees, cfg, root, of.here),
        registered: FileId::read(&of.git_dir.join("commondir"))?.mtime,
    };
    let goal = Goal {
        commit,
        place: of.stage,
        itself: Some(root),
        only: None,
        rebuilding: false,
        caches: true,
    };
    let mut table = Table::observe(repo, cfg, of.trees, goal)?;
    Maker::judge(&mut filler, &mut table, false)?;
    let (_, made) = gather(&mut table, Intent::Fill, &mut filler)?;
    let ready = match made {
        Some(made) => made.part,
        None => filler.settle(&mut table, None, of.stage)?.0,
    };
    release_unless_mounted(&mut table, &ready);
    Ok(Brought {
        ready,
        local_root: filler.local_root,
        table,
    })
}

/// 内容都已经在副本里，热基线的那一代可以清理了。
pub(super) fn release_unless_mounted(table: &mut Table, ready: &[Ready]) {
    if !ready.iter().any(|r| matches!(r.how, How::Mount(_))) {
        table.release();
    }
}

/// 给已存在的 linked worktree 带入缓存。主工作区不处理。
/// `here` 是用户创建它时所在的目录，不清楚时为 `None`。
pub fn run(git: &Git, worktree: &Path, here: Option<&Path>) -> Result<CacheReport> {
    let mut report = CacheReport::default();
    let repo = Repo::at(git, worktree)?;
    let cfg = Config::load(config_root(&repo).as_deref());
    if !cfg.enabled || cfg.mode == Mode::Strict {
        return Ok(report);
    }
    let dst = canonical(worktree);
    // 这样的卷上无法不覆盖地装入缓存。
    if !installs_exclusively(&dst) || !installs_exclusively(&repo.common_dir) {
        return Ok(report);
    }
    // 之后只认这个目录与它的登记，不再按路径重新查找。
    let target = Anchor::open(&dst)?;
    let git_dir = canonical(&resolve_git_dir(&dst).context("no .git in the worktree")?);
    let trees = repo.worktrees()?;
    let is_main = |i: usize| i == 0 && !trees[0].bare;
    let Some(tree) = trees
        .iter()
        .enumerate()
        .find(|(i, w)| !is_main(*i) && canonical(&w.root) == dst)
        .map(|(_, w)| Worktree {
            root: dst.clone(),
            ..w.clone()
        })
        .filter(|w| w.head.is_some())
    else {
        return Ok(report);
    };
    sched::set_jobs(cfg.jobs);
    sched::set_eager(true);
    let _foreground = quota::foreground();
    let _active = txn::enter(&repo)?;
    txn::tidy(&repo);

    let txn = Txn::beside(&repo, &dst)?;
    // 工作区已经由 git 检出好，缓存带到一半被终止也不影响使用。
    txn.mark_usable()?;
    let existing = Existing {
        repo: &repo,
        cfg: &cfg,
        trees: &trees,
        tree: &tree,
        git_dir: &git_dir,
        stage: txn.stage(),
        here,
    };
    let brought = bring(&existing)?;
    interrupt::check()?;
    report.local_root = brought.local_root;
    let index = git_dir.join("index");
    let site = Site {
        repo: &repo,
        cfg: &cfg,
        dst: &dst,
        git_dir: &git_dir,
        index: &index,
        target: &target,
        // 目录没变时，里面的 `.git` 也可能已经换成另一个仓库。
        intact: &|| {
            target.in_place() && resolve_git_dir(&dst).is_some_and(|d| canonical(&d) == git_dir)
        },
        ask: &|| git.detached(&git_dir, &dst, &index),
    };
    let complete = install_caches(&site, brought.ready, &mut report)?;
    drop(brought.table);
    txn.finish();
    if !complete {
        ui::warn(pick(
            "工作区在此期间被移走，没有带入其余缓存",
            "the worktree was moved in the meantime, so the remaining caches were not brought along",
        ));
    }
    Ok(report)
}
