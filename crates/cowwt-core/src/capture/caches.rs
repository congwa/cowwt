//! 一个来源里的全部缓存：扫描、克隆，再整体核对一次。
//!
//! 缓存之间可能有依赖，例如 `.next` 由 `node_modules` 构建，所以要等全部克隆完再一起核对，
//! 不能逐项核对。

use super::inputs::Inputs;
use crate::checkpoint;
use crate::config::Config;
use crate::facts::cache::{describe, is_building, since, Detail, VOLATILE};
use crate::facts::carried::Filled;
use crate::facts::installed::{self, is_modules};
use crate::facts::locks::{LockFiles, Target};
use crate::facts::times;
use crate::fs::{self, FileId, TreeScan};
use crate::git::index::HashKind;
use crate::interrupt;
use crate::pattern::Match;
use crate::sched::{self, Channel};
use crate::txn;
use crate::ui::Cause;
use anyhow::Result;
use cowwt_decide::{protocol, State, Time};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 副本里的缓存怎样到达目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    Clone,
    /// 完整拷贝，只用于用户显式建立叠加用的热基线。
    Copy,
    /// 留在热基线里，由目标叠加挂载。
    Mount,
}

/// 副本里的一项缓存。
pub(crate) struct Taken {
    /// 以 `/` 分隔的相对路径。
    pub rel: String,
    /// 内容所在的位置；[`Way::Mount`] 时就是热基线里的目录。
    pub at: PathBuf,
    pub way: Way,
    pub scan: TreeScan,
    pub detail: Detail,
    /// 建立它的那一次安装在哪个目录里执行；只有 `node_modules` 才有。
    pub home: Option<String>,
}

/// 没能带入的一项与原因。
pub(crate) type Lost = (String, Cause);

/// 从哪里、怎样带。
pub(crate) struct From<'a> {
    pub root: &'a Path,
    pub cfg: &'a Config,
    /// 全部工作区的根目录，缓存里若套着它们就跳过。
    pub roots: &'a [PathBuf],
    pub stage: &'a Path,
    pub way: Way,
    /// 源码早已写出时，它登记建立的时间。
    pub registered: Option<Time>,
    pub filled: &'a Filled,
    pub locks: &'a LockFiles,
    /// 目标提交里的锁文件。
    pub target: &'a Target,
    pub inputs: &'a Inputs<'a>,
    pub hash: HashKind,
    /// 热基线记下的情况；来源是工作区时为 `None`。
    pub record: Option<&'a (dyn Fn(&str) -> Detail + Sync)>,
    /// 完整拷贝时，这些位置虽然在另一个卷上也照常读取：由本工具叠加挂载的缓存。
    pub mounts: &'a [PathBuf],
    /// 还有别的来源带着它，不必在这里重来。
    pub is_elsewhere: &'a (dyn Fn(&str) -> bool + Sync),
}

/// 命中排除规则的，以及套在里面的其他工作区。
pub(crate) fn skipped(
    root: &Path,
    rel: &str,
    inner: &Path,
    cfg: &Config,
    roots: &[PathBuf],
) -> bool {
    let full = Path::new(rel).join(inner);
    let name = crate::facts::cache::slashed(&full);
    let excluded = |p: &crate::pattern::Pattern| p.matches(&name) == Match::Full;
    cfg.exclude.iter().any(excluded) || roots.contains(&root.join(&full))
}

impl From<'_> {
    fn scan(&self, rel: &str) -> Result<TreeScan, Cause> {
        let at = self.root.join(rel);
        let elsewhere = || Some(FileId::read(&at).ok()?.dev != FileId::read(self.root).ok()?.dev);
        let is_ours = || self.way == Way::Copy && self.mounts.contains(&fs::canonical(&at));
        if elsewhere() != Some(false) && !is_ours() {
            return Err(Cause::Gap(fs::Why::OtherVolume.to_string()));
        }
        let skip = |inner: &Path| skipped(self.root, rel, inner, self.cfg, self.roots);
        let found = fs::scan(&at, &skip).map_err(|e| Cause::Failed(format!("{e:#}")))?;
        // 少了一部分的依赖比没有更糟。
        found.sound().map_err(|gap| Cause::Gap(gap.to_string()))
    }

    /// 依赖从装完或带入到现在没有增减过包。热基线与别的缓存不必核对。
    fn is_whole(&self, rel: &str, scan: &TreeScan, own: Time) -> bool {
        if self.record.is_some() || !is_modules(rel) {
            return true;
        }
        let install = self.locks.install(self.root, rel);
        let times = [install.as_ref().map(|i| i.at), self.filled.placed(rel)];
        let Some(since) = times.into_iter().flatten().max() else {
            return false;
        };
        let skip = |inner: &Path| skipped(self.root, rel, inner, self.cfg, self.roots);
        installed::is_whole(self.root, rel, scan, own, since, install.as_deref(), skip)
    }

    /// 同一次安装建立的几个 `node_modules` 要么全都带入，要么都不带：少了其中一个，里面的
    /// 包会静默地换成上级目录里的另一个版本。`refused` 是没有采集就已经放弃的。
    fn keep_together(&self, kept: &mut Vec<Taken>, lost: &mut Vec<Lost>, refused: &[String]) {
        let all = lost.iter().map(|(rel, _)| rel).chain(refused);
        let torn: HashSet<&str> = all.filter_map(|rel| self.home(rel)).collect();
        let torn: HashSet<String> = torn.into_iter().map(str::to_owned).collect();
        for item in std::mem::take(kept) {
            if item.home.as_ref().is_some_and(|home| torn.contains(home)) {
                if item.way != Way::Mount {
                    let _ = txn::discard_staged(&item.at, Path::new(""));
                }
                lost.push((item.rel, Cause::Incomplete));
            } else {
                kept.push(item);
            }
        }
    }

    fn home<'r>(&self, rel: &'r str) -> Option<&'r str> {
        let is_one = is_modules(rel);
        is_one.then(|| installed::home(self.root, rel)).flatten()
    }

    /// 扫描并克隆一项。`nth` 用来命名暂存位置。
    fn one(&self, rel: &str, nth: usize) -> Result<Taken, Cause> {
        let src = self.root.join(rel);
        if is_building(&src) {
            return Err(Cause::Building);
        }
        let own = FileId::read(&src).map_err(|e| Cause::Failed(e.to_string()))?;
        let scan = self.scan(rel)?;
        let detail = match self.record {
            Some(record) => record(rel),
            None => {
                let placed = self.filled.placed(rel);
                let since = since(self.root, rel, placed);
                let changed = times::in_scan(&src, &scan, own.mtime, placed, since);
                describe(self.root, rel, changed, self.filled, self.locks, self.hash)
            }
        };
        if detail.state == State::Partial || !self.is_whole(rel, &scan, own.mtime) {
            return Err(Cause::Incomplete);
        }
        if self.target.has(rel) && !self.target.agrees(rel, &detail.locks) {
            return Err(Cause::OtherLock);
        }
        let since = since(self.root, rel, self.filled.placed(rel));
        if !self.inputs.agree(rel, &scan, since) {
            return Err(Cause::OtherInput);
        }
        let staged = self.stage.join(format!("cache-{nth}"));
        let done = match self.way {
            Way::Clone => fs::clone_tree(&src, &staged, &scan),
            Way::Copy => fs::copy_tree(&src, &staged, &scan),
            Way::Mount => Ok(()),
        };
        let at = if self.way == Way::Mount { src } else { staged };
        if let Err(e) = done {
            let _ = txn::discard_staged(&at, Path::new(""));
            return Err(Cause::Failed(format!("{e:#}")));
        }
        Ok(Taken {
            rel: rel.to_owned(),
            at,
            way: self.way,
            scan,
            detail,
            home: self.home(rel).map(str::to_owned),
        })
    }

    /// 核对来源与克隆开始之前相同。变化只出在 [`VOLATILE`] 目录里时（开发服务器开着就是
    /// 这样），其余部分前后一致，从副本里去掉这些目录就能用。
    fn check(&self, item: &mut Taken) -> Result<(), Cause> {
        let after = self.scan(&item.rel)?;
        if !same_tree(&item.scan, &after) {
            let roots = volatile_only(&item.scan, &after).ok_or(Cause::Unsteady)?;
            remove(item, &roots)?;
        }
        // 构建可能在扫描之后才开始，此时的产物同样不完整。
        if is_building(&self.root.join(&item.rel)) {
            return Err(Cause::Building);
        }
        Ok(())
    }

    /// 源码早已写出，不早于登记的内容不能要。它们都在 [`VOLATILE`] 目录里时，与
    /// [`Self::check`] 一样只从副本里去掉这些目录。
    fn keep_older(&self, item: &mut Taken, registered: Time) -> Result<(), Cause> {
        let files = item.scan.files.iter().zip(&item.scan.ids);
        let new = files.filter(|(_, id)| !protocol::predates_checkout(id.mtime, registered));
        let roots: Option<HashSet<PathBuf>> = new.map(|(rel, _)| volatile_root(rel)).collect();
        let roots = roots.ok_or(Cause::AfterCheckout)?;
        if roots.is_empty() {
            return Ok(());
        }
        // 留在热基线里挂载的，不能改动。
        if item.way == Way::Mount {
            return Err(Cause::AfterCheckout);
        }
        remove(item, &roots)
    }

    /// 全部一起核对，返回没有通过的。
    fn check_all(&self, items: Vec<Taken>) -> Result<(Vec<Taken>, Vec<Lost>)> {
        // 热基线持有期间不会变化。
        if self.record.is_some() {
            return Ok((items, Vec::new()));
        }
        let checked = sched::map(Channel::Read, items, |mut item| {
            let done = self.check(&mut item);
            Ok((item, done))
        })?;
        let (mut kept, mut lost) = (Vec::new(), Vec::new());
        for (item, done) in checked {
            match done {
                Ok(()) => kept.push(item),
                Err(cause) => {
                    let _ = txn::discard_staged(&item.at, Path::new(""));
                    lost.push((item.rel, cause));
                }
            }
        }
        Ok((kept, lost))
    }

    /// `refused` 是已经知道不能带入、不必采集的。
    pub fn take(&self, names: &[String], refused: &[String]) -> Result<(Vec<Taken>, Vec<Lost>)> {
        let (mut kept, mut lost) = (Vec::new(), Vec::new());
        let torn: HashSet<&str> = refused.iter().filter_map(|rel| self.home(rel)).collect();
        for (nth, rel) in names.iter().enumerate() {
            interrupt::check()?;
            // 见 `keep_together`；已经知道不带的，不必先克隆。
            if self.home(rel).is_some_and(|home| torn.contains(home)) {
                lost.push((rel.clone(), Cause::Incomplete));
                continue;
            }
            match self.one(rel, nth) {
                Ok(item) => kept.push(item),
                Err(cause) => lost.push((rel.clone(), cause)),
            }
        }
        checkpoint::reach("capture.cloned");
        let (mut kept, changed) = self.check_all(kept)?;
        // 只有这个来源带着的，再来一次。
        let (alone, others): (Vec<Lost>, Vec<Lost>) =
            changed.into_iter().partition(|(rel, cause)| {
                matches!(cause, Cause::Unsteady) && !(self.is_elsewhere)(rel)
            });
        lost.extend(others);
        if !alone.is_empty() {
            for (nth, (rel, _)) in alone.into_iter().enumerate() {
                interrupt::check()?;
                match self.one(&rel, names.len() + nth) {
                    Ok(item) => kept.push(item),
                    Err(cause) => lost.push((rel, cause)),
                }
            }
            checkpoint::reach("capture.recloned");
            // 先前核对过的也要再核对：它们与刚重新克隆的可能有依赖。
            let changed;
            (kept, changed) = self.check_all(kept)?;
            lost.extend(changed);
        }
        if let Some(registered) = self.registered {
            let mut old = Vec::new();
            for mut item in kept {
                match self.keep_older(&mut item, registered) {
                    Ok(()) => old.push(item),
                    Err(cause) => {
                        if item.way != Way::Mount {
                            let _ = txn::discard_staged(&item.at, Path::new(""));
                        }
                        lost.push((item.rel, cause));
                    }
                }
            }
            kept = old;
        }
        self.keep_together(&mut kept, &mut lost, refused);
        Ok((kept, lost))
    }
}

/// 从副本里去掉 `roots` 这些目录。
fn remove(item: &mut Taken, roots: &HashSet<PathBuf>) -> Result<(), Cause> {
    for root in roots {
        txn::discard_staged(&item.at, root).map_err(|e| Cause::Failed(format!("{e:#}")))?;
    }
    item.scan.without(roots);
    Ok(())
}

/// 两次扫描的差别全部落在 [`VOLATILE`] 目录里时，返回这些目录。
fn volatile_only(before: &TreeScan, after: &TreeScan) -> Option<HashSet<PathBuf>> {
    let roots: Option<HashSet<PathBuf>> = changed(before, after)
        .into_iter()
        .map(volatile_root)
        .collect();
    roots.filter(|found| !found.is_empty())
}

/// `a` 里有、`b` 里没有或不同的条目。
fn missing<'a>(a: &'a TreeScan, b: &TreeScan) -> Vec<&'a Path> {
    let files: HashMap<&Path, &FileId> = b.files.iter().map(PathBuf::as_path).zip(&b.ids).collect();
    let dirs: HashSet<&Path> = b.dirs.iter().map(PathBuf::as_path).collect();
    let links: HashSet<&(PathBuf, PathBuf)> = b.links.iter().collect();
    let moved = a.files.iter().zip(&a.ids);
    let moved = moved.filter(|(rel, id)| files.get(rel.as_path()) != Some(id));
    let gone = a.dirs.iter().filter(|d| !dirs.contains(d.as_path()));
    let relinked = a.links.iter().filter(|l| !links.contains(l));
    moved
        .map(|(rel, _)| rel.as_path())
        .chain(gone.map(PathBuf::as_path))
        .chain(relinked.map(|l| l.0.as_path()))
        .collect()
}

/// 两次扫描之间增加、消失或改动过的条目。
fn changed<'a>(a: &'a TreeScan, b: &'a TreeScan) -> Vec<&'a Path> {
    let mut out = missing(a, b);
    out.extend(missing(b, a));
    // 锁定标志变过的目录，副本里可能还带着标志。
    if a.locked != b.locked {
        let (before, after): (HashSet<_>, HashSet<_>) =
            (a.locked.iter().collect(), b.locked.iter().collect());
        out.extend(before.symmetric_difference(&after).map(|p| p.as_path()));
    }
    out
}

/// `rel` 所在的最外层 [`VOLATILE`] 目录。
fn volatile_root(rel: &Path) -> Option<PathBuf> {
    let mut at = PathBuf::new();
    for part in rel.parent()?.components() {
        at.push(part);
        if VOLATILE.iter().any(|name| part.as_os_str() == *name) {
            return Some(at);
        }
    }
    // 这个目录自己整个出现或消失。
    let own = rel.file_name()?;
    VOLATILE
        .iter()
        .any(|name| own == *name)
        .then(|| rel.to_path_buf())
}

fn same_tree(a: &TreeScan, b: &TreeScan) -> bool {
    // 数目相同时，一边的每一项都在另一边，两边就相同，不必反过来再查一遍。
    let is_as_long = a.files.len() == b.files.len() && a.links.len() == b.links.len();
    is_as_long && a.dirs == b.dirs && a.locked == b.locked && missing(a, b).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(all: &[&str]) -> TreeScan {
        TreeScan {
            dirs: all.iter().map(PathBuf::from).collect(),
            ..TreeScan::default()
        }
    }

    #[test]
    fn only_volatile_directories_may_change() {
        let before = dirs(&["pkg", "pkg/.vite"]);
        assert!(same_tree(&before, &before));
        let after = dirs(&["pkg", "pkg/.vite", "pkg/.vite/deps"]);
        let roots = volatile_only(&before, &after).unwrap();
        assert_eq!(roots, HashSet::from([PathBuf::from("pkg/.vite")]));
        let more = dirs(&["other", "pkg", "pkg/.vite"]);
        assert!(volatile_only(&before, &more).is_none());
        assert_eq!(volatile_root(Path::new("cache")), Some("cache".into()));
        assert_eq!(volatile_root(Path::new("cached/x")), None);
    }
}
