//! 热基线的更新：观察、决定、采集、合成，再切换到新的一代。

use super::gather::{gather, Made, Maker};
use crate::capture::pin::Fresh;
use crate::capture::{collect, Copy, Order, Place};
use crate::commit::baseline::{clean, forget, switch};
use crate::compose::{settle, write_index, How};
use crate::config::{Config, Verify};
use crate::facts::baseline::{self, Record, FORMAT};
use crate::facts::carried::Carried;
use crate::facts::fit::Judge;
use crate::facts::{Donor, Goal, Table};
use crate::fs::{canonical, Anchor};
use crate::git::cmd::{capture, capture_within, offline, plain_index};
use crate::git::index::Index;
use crate::git::{Repo, Worktree};
use crate::lock::{Attempt, FileLock, Patience, Share};
use crate::repos::register_repo;
use crate::sched::{self, priority, quota};
use crate::txn::{self, Installed, Txn};
use crate::ui::{self, Cause};
use anyhow::{anyhow, bail, Context, Result};
use cowwt_decide::{Decision, Intent, Reason, Refusal, Step};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 移除工作区时顺带更新热基线，写出源码最多等这么久：副本与目标只差几个文件，平常不到
/// 一秒。到时还没有写完就保留原来的热基线。
const CHECKOUT_WAIT: Duration = Duration::from_secs(10);

/// 更新的结果。
#[derive(Debug)]
pub enum Refreshed {
    Switched {
        record: Record,
        /// 取自哪个工作区；`None` 表示沿用原来的缓存，只更新了源码。
        from: Option<PathBuf>,
        /// 与原来相比不再带着、变旧、变得与锁文件不一致的缓存；没有时为 `None`。
        worse: Option<Cause>,
    },
    /// 已是最新，没有重建。
    UpToDate(Record),
}

/// 更新热基线。`from` 指定以哪个工作区为准，缺省时自动选择。以后台优先级运行。
pub fn refresh(repo: &Repo, cfg: &Config, from: Option<&Path>) -> Result<Refreshed> {
    sched::set_jobs(cfg.jobs);
    priority::background(|| {
        let _active = txn::enter(repo)?;
        txn::tidy(repo);
        let lock = wait_for_turn(repo)?;
        let trees = repo.worktrees()?;
        let done = match from {
            Some(path) => {
                let path = known(&trees, path)?;
                update(repo, cfg, &trees, Some(&path), Intent::From)
            }
            None => update(repo, cfg, &trees, None, |_| Intent::Refresh),
        };
        drop(lock);
        clean(repo);
        done
    })
}

/// 移交的结果。
pub enum HandedOver {
    Done(Record),
    /// 保留现有的热基线。
    Kept(anyhow::Error),
}

/// 移除工作区之前把它的缓存移交给热基线。调用方正等着这条命令返回，所以与新建一样按普通
/// 优先级尽快做完。`explicit` 表示用户明确要求：不够格时报错，也愿意排队。
pub fn hand_over(repo: &Repo, cfg: &Config, from: &Path, explicit: bool) -> Result<HandedOver> {
    sched::set_jobs(cfg.jobs);
    sched::set_eager(true);
    let _foreground = quota::foreground();
    let _active = txn::enter(repo)?;
    let lock = if explicit {
        wait_for_turn(repo)?
    } else {
        let path = baseline::rebuild_lock(repo);
        match FileLock::lock(&path, Share::Exclusive, Patience::None) {
            Attempt::Taken(lock) => lock,
            // 排队只会把热基线从头再建一遍，而最后留下来的只有一份。
            Attempt::Busy => {
                return Ok(HandedOver::Kept(anyhow!(pick(
                    "其他命令正在更新热基线",
                    "another command is updating the warm baseline"
                ))));
            }
            Attempt::Unopenable(e) => {
                ui::warn(&tr!(
                    "无法打开 {}，没有移交缓存: {e}",
                    "cannot open {}, so the caches were not handed over: {e}",
                    path.display()
                ));
                return Ok(HandedOver::Kept(e.into()));
            }
        }
    };
    let trees = repo.worktrees()?;
    let intent = if explicit {
        Intent::Warm
    } else {
        Intent::HandOver
    };
    let done = update(repo, cfg, &trees, Some(from), intent);
    drop(lock);
    clean(repo);
    match done {
        Ok(Refreshed::Switched { record, .. } | Refreshed::UpToDate(record)) => {
            Ok(HandedOver::Done(record))
        }
        Err(e) if explicit => Err(e),
        Err(e) => Ok(HandedOver::Kept(e)),
    }
}

fn wait_for_turn(repo: &Repo) -> Result<FileLock> {
    let path = baseline::rebuild_lock(repo);
    FileLock::wait(&path).with_context(|| tr!("无法打开 {}", "cannot open {}", path.display()))
}

/// 指定的工作区在仓库里登记的位置。
fn known(trees: &[Worktree], path: &Path) -> Result<PathBuf> {
    let wanted = canonical(path);
    let mut usable = trees.iter().filter(|w| Donor::from_worktree(w).is_some());
    let found = usable.find(|w| canonical(&w.root) == wanted);
    Ok(found
        .with_context(|| {
            tr!(
                "{} 不是该仓库的工作区",
                "{} is not a worktree of this repository",
                path.display()
            )
        })?
        .root
        .clone())
}

/// 热基线的源码固定在默认分支。
fn commit_for(repo: &Repo, trees: &[Worktree], from: Option<&Path>) -> Result<String> {
    let named = || {
        let from = canonical(from?);
        trees
            .iter()
            .find(|w| canonical(&w.root) == from)?
            .head
            .clone()
    };
    repo.default_commit()
        .map(str::to_owned)
        .or_else(named)
        .or_else(|| repo.commit("HEAD"))
        .with_context(|| pick("仓库还没有任何提交", "the repository has no commits yet"))
}

fn observe<'a>(
    repo: &'a Repo,
    cfg: &'a Config,
    trees: &[Worktree],
    commit: &'a str,
    state: &'a Path,
    only: Option<&'a Path>,
) -> Result<Table<'a>> {
    std::fs::create_dir_all(state)?;
    let goal = Goal {
        commit,
        place: state,
        itself: None,
        only,
        rebuilding: true,
        caches: true,
    };
    let mut table = Table::observe(repo, cfg, trees, goal)?;
    table.resolve_fits()?;
    Ok(table)
}

/// 调用方须持有重建锁。
fn update(
    repo: &Repo,
    cfg: &Config,
    trees: &[Worktree],
    from: Option<&Path>,
    intent: impl FnOnce(usize) -> Intent,
) -> Result<Refreshed> {
    let commit = commit_for(repo, trees, from)?;
    let state = repo.state_dir();
    let mut table = observe(repo, cfg, trees, &commit, &state, from)?;
    let named = match from {
        None => 0,
        Some(path) => table.worktrees().next().with_context(|| {
            tr!(
                "{} 不能作为来源",
                "{} cannot be used as the source",
                path.display()
            )
        })?,
    };
    // 调用方已经核对过：没有合并、有改动的工作区不会走到这里。
    if from.is_some() {
        let source = &mut table.facts.sources[named];
        (source.dirty, source.merged) = (false, true);
    }
    let intent = intent(named);
    let mut builder = Builder {
        repo,
        cfg,
        home: trees.iter().find(|w| !w.bare).map(|w| w.root.clone()),
        is_asked: intent != Intent::HandOver(named),
    };
    let (made, used) = gather(&mut table, intent, &mut builder)?;
    let Some(used) = used else {
        return refused(repo, &table, &made, named);
    };
    let Made {
        source, held, part, ..
    } = used;
    let worse = matches!(intent, Intent::From(_)).then(|| table.losses(source, &held));
    let worse = worse
        .filter(|found| !found.is_none())
        .map(|found| table.shortfall(source, &found));
    let Part { fresh, txn, caches } = part;
    txn.finish();
    let record = Record {
        format: FORMAT,
        generation: fresh.at.name(),
        commit: commit.clone(),
        created_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs(),
        caches,
    };
    switch(repo, fresh, &record, &made.step)?;
    // 卸载时据此清理仓库里的状态；登记不上不影响已经换好的热基线。
    if let Err(e) = register_repo(repo) {
        ui::detail(&format!("{e:#}"));
    }
    let donor = &table.sites[source].donor;
    Ok(Refreshed::Switched {
        record,
        from: (!donor.is_baseline()).then(|| donor.root.clone()),
        worse,
    })
}

/// 没有更新的原因。已是最新不算失败。
fn refused(repo: &Repo, table: &Table, made: &Decision, named: usize) -> Result<Refreshed> {
    let Step::Stop(why) = &made.step else {
        bail!("no copy was made");
    };
    let apart = || {
        anyhow!(pick("该卷不支持写时复制，热基线会占用完整空间；如需在 Linux 上叠加共享，请设置 fallback = \"overlay\"", "this volume does not support copy-on-write, so a warm baseline would take up its full size. To share it through an overlay on Linux, set fallback = \"overlay\""))
    };
    let is_apart = |at: Option<usize>| {
        let mut all = made.losers.iter();
        all.any(|(i, r)| *r == Reason::Apart && at.is_none_or(|at| at == *i))
    };
    Err(match why {
        Refusal::UpToDate => match baseline::current(repo) {
            Some(record) => return Ok(Refreshed::UpToDate(record)),
            None => anyhow!(pick("没有热基线", "there is no warm baseline")),
        },
        Refusal::Unfit if is_apart(Some(named)) => apart(),
        Refusal::NoSource if is_apart(None) => apart(),
        Refusal::Unfit => match made.losers.iter().find(|(at, _)| *at == named) {
            Some((_, reason)) => {
                let (label, cause) = (table.label(named), table.cause(named, reason));
                match cause {
                    Cause::Worse { .. } => anyhow!(tr!(
                        "{label} 的缓存不如现有的热基线: {cause}",
                        "the caches of {label} are worse than the current warm baseline: {cause}"
                    )),
                    cause => anyhow!(tr!(
                        "{label} 不能作为来源: {cause}",
                        "{label} cannot be used as the source: {cause}"
                    )),
                }
            }
            None => no_source(),
        },
        Refusal::Lost(lost) => {
            let names: Vec<String> = lost.iter().map(|&i| table.caches[i].clone()).collect();
            anyhow!(tr!(
                "{} 没能带入（原因可用 COWWT_VERBOSE=1 查看），保留现有的热基线",
                "could not bring along {} (see why with COWWT_VERBOSE=1), so the current warm baseline is kept",
                ui::list(&names)
            ))
        }
        Refusal::NoSource | Refusal::NoCaches => no_source(),
    })
}

fn no_source() -> anyhow::Error {
    anyhow!(pick(
        "没有可用作来源的工作区",
        "no worktree can be used as the source"
    ))
}

/// 建立新的一代：采集与合成都在它自己的目录里进行。
struct Builder<'a> {
    repo: &'a Repo,
    cfg: &'a Config,
    /// 来源是热基线时，属性文件的相对路径以主工作区为准。
    home: Option<PathBuf>,
    /// 用户明确要求更新，愿意等，也可以联网。
    is_asked: bool,
}

/// 正在建立的一代。中途放弃时放开 `.pin`，由随后的清理删除。
struct Part {
    txn: Txn,
    caches: Vec<Carried>,
    fresh: Fresh,
}

impl Maker for Builder<'_> {
    type Part = Part;

    fn capture(&mut self, table: &Table, source: usize, _nth: usize) -> Result<(Copy, Part)> {
        let repo = self.repo;
        let fresh = Fresh::create(repo)
            .with_context(|| pick("无法建立新的热基线", "cannot create the new warm baseline"))?;
        let tree = fresh.at.tree();
        std::fs::create_dir(&tree)?;
        let txn = Txn::beside(repo, &tree)?;
        let donor = &table.sites[source].donor;
        let home = match &self.home {
            Some(home) if donor.is_baseline() => home,
            _ => &donor.root,
        };
        let order = Order {
            stage: txn.stage(),
            dst: &tree,
            place: Some(Place {
                tree: &tree,
                git_dir: &repo.common_dir,
                home: &canonical(home),
                ask: &|| repo.git_cmd(),
                verify_content: self.cfg.verify == Verify::Content,
            }),
            registered: None,
        };
        let copy = collect(table, source, &order)?;
        let part = Part {
            txn,
            caches: Vec::new(),
            fresh,
        };
        Ok((copy, part))
    }

    fn judge(&mut self, table: &mut Table, _short: bool) -> Result<()> {
        table.resolve_fits()
    }

    fn compose(
        &mut self,
        table: &mut Table,
        copy: &mut Copy,
        part: &mut Part,
        _nth: usize,
    ) -> Result<Vec<String>> {
        let (git, common) = (&self.repo.git, &self.repo.common_dir);
        let (tree, index) = (part.fresh.at.tree(), part.fresh.at.index());
        write_index(copy, &index)?;
        let mut checkout = git.detached(common, &tree, &index);
        plain_index(&mut checkout);
        if let Some(source) = &copy.tree {
            checkout.arg("-c").arg(&source.attributes);
        }
        checkout.args(["read-tree", "--reset", "-u", table.commit()]);
        if self.is_asked {
            capture(&mut checkout)?;
        } else {
            // 部分克隆的仓库里可能缺少要写出的内容，LFS 之类的过滤器也可能去下载。
            let log = part.txn.stage().join("said");
            capture_within(offline(&mut checkout), CHECKOUT_WAIT, &log)?;
        }

        let parsed = Index::parse(std::fs::read(&index)?, self.repo.hash)?;
        let judge = Judge {
            ask: &|| git.detached(common, &tree, &index),
            index: &parsed,
            present: Some(&tree),
            cfg: self.cfg,
        };
        // 单个配置文件可能含有密钥，不长期留在隐藏目录里。
        let made = settle(table, Some(copy), Vec::new(), &judge)?;
        let mut dropped = made.dropped;
        let target = Anchor::open(&tree)?;
        let mut homes = HashMap::new();
        let mut torn = HashSet::new();
        for item in made.ready {
            crate::interrupt::check()?;
            let How::Install(staged) = &item.how else {
                continue;
            };
            match (txn::install_at(&target, staged, &item.rel)?, item.carried) {
                (Installed::Yes, Some(carried)) => {
                    homes.extend(item.home.map(|home| (carried.path.clone(), home)));
                    part.caches.push(carried);
                }
                (_, carried) => {
                    torn.extend(item.home);
                    dropped.extend(carried.map(|c| c.path));
                }
            }
        }
        // 一次安装的几个 `node_modules` 同进同出。
        for carried in std::mem::take(&mut part.caches) {
            if homes.get(&carried.path).is_some_and(|h| torn.contains(h)) {
                txn::discard_staged(&tree, Path::new(&carried.path))?;
                dropped.push(carried.path);
            } else {
                part.caches.push(carried);
            }
        }
        Ok(dropped)
    }
}

/// `baseline status` 显示的内容。
pub struct Status {
    pub record: Record,
    pub tree: PathBuf,
    /// 每个不能用来更新热基线的工作区与原因。
    pub others: Vec<(PathBuf, Cause)>,
    pub next: Next,
}

/// 现在执行 `baseline refresh` 会怎样。
pub enum Next {
    /// 换成这个工作区的缓存。
    Switch(PathBuf),
    /// 缓存不变，源码跟上默认分支。
    FollowSource,
    UpToDate,
    /// 不会更新，附原因。
    Nothing(String),
}

/// 运行一次“刷新”的决定，不采集。没有热基线时返回 `None`。
pub fn status(repo: &Repo, cfg: &Config) -> Result<Option<Status>> {
    let Some(record) = baseline::current(repo) else {
        return Ok(None);
    };
    let tree = baseline::tree(repo).unwrap_or_default();
    sched::set_jobs(cfg.jobs);
    let _active = txn::enter(repo)?;
    let trees = repo.worktrees()?;
    let commit = commit_for(repo, &trees, None)?;
    let state = repo.state_dir();
    let mut table = observe(repo, cfg, &trees, &commit, &state, None)?;
    let made = loop {
        let made = table.decide(Intent::Refresh, &[]);
        match &made.step {
            Step::Look(sources) => table.look(sources)?,
            _ => break made,
        }
    };
    let next = match &made.step {
        Step::Capture(at) if table.sites[*at].donor.is_baseline() => Next::FollowSource,
        Step::Capture(at) => Next::Switch(table.sites[*at].donor.root.clone()),
        _ => match refused(repo, &table, &made, 0) {
            Ok(_) => Next::UpToDate,
            Err(e) => Next::Nothing(format!("{e:#}")),
        },
    };
    let others = made
        .losers
        .iter()
        .filter(|(at, _)| !table.sites[*at].donor.is_baseline())
        .map(|(at, reason)| {
            (
                table.sites[*at].donor.root.clone(),
                table.cause(*at, reason),
            )
        })
        .collect();
    Ok(Some(Status {
        record,
        tree,
        others,
        next,
    }))
}

/// 删除热基线的结果。
pub struct Cleared {
    pub existed: bool,
    /// 仍被读取或挂载、留到之后清理的代数。
    pub left: usize,
}

/// 删除当前的热基线。
pub fn clear(repo: &Repo) -> Result<Cleared> {
    let _active = txn::enter(repo)?;
    let lock = wait_for_turn(repo)?;
    let existed = forget(repo)?;
    drop(lock);
    Ok(Cleared {
        existed,
        left: clean(repo),
    })
}
