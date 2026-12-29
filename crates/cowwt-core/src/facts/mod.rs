//! 观察：把仓库与各工作区的现状整理成一张事实表。
//!
//! 事实表是一次命令里唯一的判断依据，其他代码不再自行读取这些信息。这里只记录看到了什么，
//! 不做选择，也不克隆内容；选择由 `cowwt-decide` 里的纯函数完成。
#![allow(clippy::disallowed_types)]

pub mod baseline;
pub(crate) mod cache;
pub mod carried;
mod commits;
mod donor;
pub(crate) mod fit;
pub(crate) mod installed;
pub mod locks;
pub(crate) mod rules;
pub(crate) mod times;

pub use cache::wanted;
pub(crate) use donor::checkout_config_in;
pub use donor::Donor;

use crate::capture::caches::skipped;
use crate::capture::pin::{self, Pinned};
use crate::capture::Copy;
use crate::config::{Config, Fallback};
use crate::fs::{canonical, overlay};
use crate::git::{Repo, Worktree};
use crate::sched::{self, Channel};
use crate::ui::Cause;
use anyhow::Result;
use cache::Detail;
use carried::{Carried, Filled};
use cowwt_decide::protocol::Broken;
use cowwt_decide::{
    Cache, Decision, Facts, Fit, Held, Identity, Intent, Kind, Matching, Reason, Shortfall, Source,
    State, Status, Step, Storage, EARLIEST,
};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// 要得到什么。
pub(crate) struct Goal<'a> {
    pub commit: &'a str,
    /// 内容要放到这个目录所在的卷，用来实测能否克隆。
    pub place: &'a Path,
    /// 目标工作区自己不作来源。
    pub itself: Option<&'a Path>,
    /// 只看这一个工作区。
    pub only: Option<&'a Path>,
    /// 更新热基线，而不是新建工作区或补缓存。
    pub rebuilding: bool,
    pub caches: bool,
}

/// 一个来源在磁盘上的情况，与事实表里的来源一一对应。
pub(crate) struct Site {
    pub donor: Donor,
    pub identity: Identity,
    pub filled: Filled,
    /// 来源是热基线时一直持有，这一代不会被清理。
    pub pin: Option<Pinned>,
    /// 与 [`Table::caches`] 一一对应。
    details: Vec<Detail>,
}

pub(crate) struct Table<'a> {
    pub repo: &'a Repo,
    pub cfg: &'a Config,
    goal: Goal<'a>,
    /// 全部工作区的根目录，查找与克隆缓存时避开。
    pub roots: Vec<PathBuf>,
    pub facts: Facts,
    /// 各项缓存的相对路径，与 `facts.fits` 一一对应。
    pub caches: Vec<String>,
    /// 与 `facts.sources` 一一对应。
    pub sites: Vec<Site>,
    locks: locks::Target,
    /// 各工作区里当前的锁文件。
    pub lock_files: locks::LockFiles,
    /// 已经实测过的卷。
    clones: HashMap<u64, bool>,
}

fn unseen(state: State) -> Detail {
    Detail {
        state,
        changed: EARLIEST,
        own: false,
        locks: Vec::new(),
    }
}

fn from_record(all: &[Carried], cache: &str) -> Detail {
    all.iter().find(|c| c.path == cache).map_or_else(
        || unseen(State::Absent),
        |c| Detail {
            state: State::Intact,
            changed: c.changed,
            own: false,
            locks: c.locks.clone(),
        },
    )
}

impl<'a> Table<'a> {
    /// 先看各工作区的移除标记，再读 `baseline.json`。看到标记说明移交已经结束，随后读到的
    /// 就是移交之后的热基线；顺序反过来，可能读到移交之前的，又排除了那个工作区。
    pub fn observe(
        repo: &'a Repo,
        cfg: &'a Config,
        trees: &[Worktree],
        goal: Goal<'a>,
    ) -> Result<Self> {
        let itself = goal.itself.map(canonical);
        let only = goal.only.map(canonical);
        let mut seen: Vec<(Donor, Identity, bool)> = Vec::new();
        for donor in trees.iter().filter_map(Donor::from_worktree) {
            let root = canonical(&donor.root);
            if Some(&root) == itself.as_ref() || only.as_ref().is_some_and(|o| *o != root) {
                continue;
            }
            if let Some(identity) = donor.identity().filter(|_| donor.index.is_file()) {
                let is_marked = donor.is_marked();
                seen.push((donor, identity, is_marked));
            }
        }
        let pinned = if goal.rebuilding || cfg.warm_baseline {
            pin::hold(repo)
        } else {
            None
        };

        let mut out = Self {
            repo,
            cfg,
            goal,
            roots: trees.iter().map(|w| w.root.clone()).collect(),
            facts: Facts::default(),
            caches: Vec::new(),
            sites: Vec::new(),
            locks: locks::Target::default(),
            lock_files: locks::LockFiles::default(),
            clones: HashMap::new(),
        };
        for (donor, identity, is_marked) in seen {
            let filled = Filled::read(donor.git_dir());
            let status = if is_marked {
                Status::Removing
            } else {
                Status::Available
            };
            out.push(donor, identity, filled, None, status);
        }
        if let Some(pinned) = pinned {
            out.push_baseline(pinned);
        }
        if out.goal.caches {
            out.find_caches()?;
        }
        out.compare()?;
        crate::checkpoint::reach("observed");
        Ok(out)
    }

    fn push(
        &mut self,
        donor: Donor,
        identity: Identity,
        filled: Filled,
        pin: Option<Pinned>,
        status: Status,
    ) {
        let is_baseline = pin.is_some();
        self.facts.sources.push(Source {
            kind: if is_baseline {
                Kind::Baseline
            } else {
                Kind::Worktree
            },
            status,
            storage: Storage::Apart,
            same_commit: donor.head == self.goal.commit,
            differs: usize::MAX,
            dirty: true,
            merged: false,
            detailed: is_baseline,
            caches: vec![Cache::ABSENT; self.caches.len()],
        });
        self.sites.push(Site {
            donor,
            identity,
            filled,
            pin,
            details: vec![unseen(State::Absent); self.caches.len()],
        });
        let at = self.sites.len() - 1;
        self.facts.sources[at].storage = self.storage(at);
    }

    fn push_baseline(&mut self, pinned: Pinned) {
        let donor = pinned.donor(self.repo);
        let Some(identity) = donor.identity() else {
            return;
        };
        self.push(
            donor,
            identity,
            Filled::Never,
            Some(pinned),
            Status::Available,
        );
        let at = self.sites.len() - 1;
        for i in 0..self.caches.len() {
            self.glance(at, i);
        }
    }

    fn storage(&mut self, at: usize) -> Storage {
        let donor = &self.sites[at].donor;
        let is_baseline = donor.is_baseline();
        let dev = self.sites[at].identity.root.dev;
        let place = self.goal.place;
        let clones = *self
            .clones
            .entry(dev)
            .or_insert_with(|| donor.shares_storage_with(place));
        let overlay = || self.cfg.fallback == Fallback::Overlay;
        if clones {
            Storage::Clone
        } else if self.goal.rebuilding && overlay() {
            Storage::Copy
        } else if is_baseline && overlay() && overlay::available() {
            Storage::Mount
        } else {
            Storage::Apart
        }
    }

    /// 粗看：各工作区里有哪些缓存，以及热基线和各工作区记下的路径。
    fn find_caches(&mut self) -> Result<()> {
        let mut all: BTreeSet<String> = BTreeSet::new();
        for site in &self.sites {
            let kept = site.pin.iter().flat_map(|p| p.record.names());
            all.extend(site.filled.paths().map(str::to_owned).chain(kept));
        }
        // 更新热基线时，以后新建用不上的也要认出来，才知道该不该重建。
        all.retain(|rel| self.goal.rebuilding || wanted(rel, self.cfg));
        let usable = |at: &usize| {
            self.sites[*at].pin.is_none() && self.facts.sources[*at].status == Status::Available
        };
        let seeds = (0..self.sites.len()).filter(usable).collect();
        let depth = (!self.goal.rebuilding).then_some(cache::SEARCH_DEPTH);
        let found = sched::walk(Channel::Read, seeds, |at: usize, _: &mut Vec<usize>| {
            let root = &self.sites[at].donor.root;
            Ok(cache::search(root, self.cfg, &self.roots, depth))
        })?;
        all.extend(found.into_iter().flatten());
        self.add_caches(all.into_iter().collect())
    }

    /// 事实表里多出几项缓存，每个来源各看一眼。
    fn add_caches(&mut self, new: Vec<String>) -> Result<()> {
        let from = self.caches.len();
        for rel in new.into_iter().filter(|_| self.goal.caches) {
            if !self.caches.contains(&rel) {
                // 不再命中白名单的，与不能放进目标一样。
                self.facts.fits.push(if wanted(&rel, self.cfg) {
                    Fit::Unknown
                } else {
                    Fit::NotIgnored
                });
                self.caches.push(rel);
            }
        }
        for (site, source) in self.sites.iter_mut().zip(&mut self.facts.sources) {
            site.details
                .resize(self.caches.len(), unseen(State::Absent));
            source.caches.resize(self.caches.len(), Cache::ABSENT);
        }
        for at in 0..self.sites.len() {
            for i in from..self.caches.len() {
                self.glance(at, i);
            }
        }
        if self.caches.len() > from {
            self.locks = self.target_locks(&self.caches[from..])?;
            for at in 0..self.sites.len() {
                for i in from..self.caches.len() {
                    self.facts.sources[at].caches[i] = self.judge(at, i);
                }
            }
        }
        // 细看过的来源不留下只看了一眼的缓存。
        let seen: Vec<usize> = (0..self.sites.len())
            .filter(|&at| self.facts.sources[at].detailed)
            .collect();
        self.look_into(&seen, from)
    }

    fn glance(&mut self, at: usize, i: usize) {
        let site = &mut self.sites[at];
        let cache = &self.caches[i];
        site.details[i] = match &site.pin {
            Some(pinned) => from_record(&pinned.record.caches, cache),
            None => unseen(cache::glance(&site.donor.root.join(cache))),
        };
        self.facts.sources[at].caches[i] = self.judge(at, i);
    }

    /// 与各来源的提交、目标提交里的锁文件比较。
    fn compare(&mut self) -> Result<()> {
        let heads: Vec<&str> = self.sites.iter().map(|s| &*s.donor.head).collect();
        let caches = self.caches.iter().map(String::as_str);
        let questions = self.locks.questions(caches);
        let found = commits::look_up(self.repo, &heads, self.goal.commit, &questions)?;
        self.locks.add(questions, found.files);
        for (site, source) in self.sites.iter().zip(&mut self.facts.sources) {
            let differs = found.differs.get(&site.donor.head);
            source.differs = differs.copied().unwrap_or(usize::MAX);
        }
        self.judge_all()
    }

    /// 目标提交里的锁文件，包括 `caches` 需要的。平常都已经查过，不启动进程。
    pub fn target_locks(&self, caches: &[String]) -> Result<locks::Target> {
        let mut out = self.locks.clone();
        let questions = out.questions(caches.iter().map(String::as_str));
        if !questions.is_empty() {
            let found = commits::look_up(self.repo, &[], self.goal.commit, &questions)?;
            out.add(questions, found.files);
        }
        Ok(out)
    }

    /// 已经知道不能带入的原因。采集时才发现的缓存还不知道，返回 `None`。
    pub fn refusal(&self, source: usize, cache: &str) -> Option<Cause> {
        let i = self.caches.iter().position(|c| c == cache)?;
        let found = &self.facts.sources[source].caches[i];
        match found.state {
            State::Partial => Some(Cause::Incomplete),
            _ if found.state.is_carried() && found.matching == Matching::Conflicts => {
                Some(Cause::OtherLock)
            }
            _ => None,
        }
    }

    fn judge_all(&mut self) -> Result<()> {
        let mut seeds = Vec::new();
        for at in 0..self.sites.len() {
            seeds.extend((0..self.caches.len()).map(|i| (at, i)));
        }
        let judged = sched::map(Channel::Read, seeds, |(at, i)| {
            Ok((at, i, self.judge(at, i)))
        })?;
        for (at, i, cache) in judged {
            self.facts.sources[at].caches[i] = cache;
        }
        Ok(())
    }

    /// 由细节得出决定函数需要的事实。
    fn judge(&self, at: usize, i: usize) -> Cache {
        let (site, name) = (&self.sites[at], &self.caches[i]);
        let detail = &site.details[i];
        let agrees = |files: &[locks::LockFile]| self.locks.agrees(name, files);
        let matching = match detail.state {
            State::Absent | State::Empty | State::Partial => Matching::Free,
            // 目标里没有它的锁文件，或者还没有查到：不必读工作区里的，它们可能很大。
            _ if !self.locks.has(name) => Matching::Free,
            State::Changing | State::Intact if agrees(&detail.locks) => Matching::Same,
            State::Changing | State::Intact => Matching::Conflicts,
            // 还没有细看：记录里的与当前的锁文件都和目标不同时，已经能确定不一致。
            State::Present => {
                let recorded = site.filled.untouched(name, EARLIEST).map(|u| u.locks());
                let current = || {
                    let root = &site.donor.root;
                    let found = self.lock_files.current(root, name, self.repo.hash);
                    found.is_some_and(|(files, _)| agrees(&files))
                };
                if recorded.is_some_and(|files| agrees(&files)) || current() {
                    Matching::Unsure
                } else {
                    Matching::Conflicts
                }
            }
        };
        Cache {
            state: detail.state,
            changed: detail.changed,
            matching,
            own: detail.own,
        }
    }

    /// 细看这些来源，全部缓存一起并行。
    pub fn look(&mut self, sources: &[usize]) -> Result<()> {
        self.look_into(sources, 0)
    }

    fn look_into(&mut self, sources: &[usize], from: usize) -> Result<()> {
        let mut seeds = Vec::new();
        for &at in sources {
            self.facts.sources[at].detailed = true;
            let site = &self.sites[at];
            if site.pin.is_none() {
                let carried = |i: &usize| site.details[*i].state.is_carried();
                let caches = (from..self.caches.len()).filter(carried);
                seeds.extend(caches.map(|i| (at, i)));
            }
        }
        let found = sched::walk(Channel::Read, seeds, |(at, i), _: &mut Vec<_>| {
            let (site, name) = (&self.sites[at], &self.caches[i]);
            let root = &site.donor.root;
            let skip = |inner: &Path| skipped(root, name, inner, self.cfg, &self.roots);
            let (filled, locks) = (&site.filled, &self.lock_files);
            let detail = cache::examine(root, name, filled, locks, self.repo.hash, &skip);
            Ok((at, i, detail))
        })?;
        for (at, i, detail) in found {
            self.sites[at].details[i] = detail;
            self.facts.sources[at].caches[i] = self.judge(at, i);
        }
        Ok(())
    }

    /// 列在 `caches` 里的一项能不能放进目标。
    pub fn fit(&self, cache: &str) -> Fit {
        let at = self.caches.iter().position(|c| c == cache);
        at.map_or(Fit::Unknown, |i| self.facts.fits[i])
    }

    /// 观察到的工作区。指定了只看哪一个时，就是那一个。
    pub fn worktrees(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.sites.len()).filter(|&at| self.sites[at].pin.is_none())
    }

    pub fn commit(&self) -> &str {
        self.goal.commit
    }

    pub fn wants_caches(&self) -> bool {
        self.goal.caches
    }

    /// 已经知道放不进目标的，不必采集。
    pub fn may_fit(&self, cache: &str) -> bool {
        self.fit(cache).allows()
    }

    /// 热基线记下的情况。
    pub fn recorded(&self, source: usize, cache: &str) -> Detail {
        let pinned = self.sites[source].pin.as_ref();
        from_record(pinned.map_or(&[], |p| &p.record.caches), cache)
    }

    /// 不会再从热基线里读取。
    pub fn release(&mut self) {
        for pinned in self.sites.iter_mut().filter_map(|s| s.pin.as_mut()) {
            pinned.release();
        }
    }

    /// 不写出源码就得出还不知道的 `fit`。
    pub fn resolve_fits(&mut self) -> Result<()> {
        let (repo, cfg, commit) = (self.repo, self.cfg, self.goal.commit);
        self.resolve_fits_by(|items| rules::fits_at_commit(repo, cfg, commit, items))
    }

    /// 由 `judge` 回答还不知道的 `fit`。
    pub fn resolve_fits_by(
        &mut self,
        judge: impl FnOnce(&[(PathBuf, bool)]) -> Result<Vec<Fit>>,
    ) -> Result<()> {
        let unknown: Vec<usize> = (0..self.caches.len())
            .filter(|&i| self.facts.fits[i] == Fit::Unknown)
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let items: Vec<(PathBuf, bool)> = unknown
            .iter()
            .map(|&i| (PathBuf::from(&self.caches[i]), true))
            .collect();
        for (i, fit) in unknown.into_iter().zip(judge(&items)?) {
            self.facts.fits[i] = fit;
        }
        Ok(())
    }

    /// 除了 `source`，还有没有别的来源带着这一项。
    pub fn is_elsewhere(&self, source: usize, cache: &str) -> bool {
        let Some(i) = self.caches.iter().position(|c| c == cache) else {
            return false;
        };
        let sources = self.facts.sources.iter().enumerate();
        let mut others = sources.filter(|(at, s)| {
            *at != source && s.status == Status::Available && s.storage != Storage::Apart
        });
        others.any(|(at, _)| self.facts.carries(at, i))
    }

    /// 把采集的结果写回来，得到决定函数认识的“手里的副本”。
    pub fn learn(&mut self, source: usize, copy: &Copy) -> Result<Held> {
        if let Some(broken) = copy.broken {
            self.facts.sources[source].status = match broken {
                Broken::Removing => Status::Removing,
                Broken::Replaced | Broken::Cleaned => Status::Replaced,
            };
        }
        let names = copy.caches.iter().map(|c| c.rel.clone());
        let lost = copy.lost.iter().map(|(rel, _)| rel.clone());
        self.add_caches(names.chain(lost).collect())?;
        for i in 0..self.caches.len() {
            let name = &self.caches[i];
            let detail = &mut self.sites[source].details[i];
            if let Some(got) = copy.caches.iter().find(|c| c.rel == *name) {
                *detail = got.detail.clone();
                detail.state = State::Intact;
            } else if let Some((_, cause)) = copy.lost.iter().find(|(rel, _)| rel == name) {
                detail.state = match cause {
                    Cause::Incomplete | Cause::OtherInput => State::Partial,
                    _ => State::Changing,
                };
                if matches!(cause, Cause::OtherLock) {
                    detail.locks.clear();
                }
            } else if copy.broken.is_none()
                && self.facts.sources[source].caches[i].is_usable()
                && detail.state.is_carried()
            {
                // 列出来源时没有见到：已被跟踪，或刚刚被删掉。
                *detail = unseen(State::Absent);
            }
            self.facts.sources[source].caches[i] = self.judge(source, i);
        }
        let brought = |name: &String| copy.caches.iter().any(|c| c.rel == *name);
        Ok(Held {
            source,
            brought: self.caches.iter().map(brought).collect(),
        })
    }

    /// 采集期间情况可能变了，重新看移除标记与热基线。
    pub fn observe_again(&mut self) -> Result<()> {
        for (site, source) in self.sites.iter().zip(&mut self.facts.sources) {
            if site.pin.is_some() || source.status != Status::Available {
                continue;
            }
            if site.donor.identity() != Some(site.identity) {
                source.status = Status::Replaced;
            } else if site.donor.is_marked() {
                source.status = Status::Removing;
            }
        }
        if !self.goal.rebuilding && self.cfg.warm_baseline {
            let held = self.sites.iter().rposition(|s| s.pin.is_some());
            let now = pin::hold(self.repo);
            let same = match (&now, held) {
                (Some(now), Some(at)) => {
                    self.sites[at].pin.as_ref().is_some_and(|p| p.at == now.at)
                }
                (None, None) => true,
                _ => false,
            };
            if same {
                return Ok(());
            }
            if let Some(at) = held {
                self.facts.sources[at].status = Status::Replaced;
            }
            if let Some(pinned) = now {
                let kept = pinned.record.names();
                self.push_baseline(pinned);
                self.add_caches(kept.into_iter().filter(|c| wanted(c, self.cfg)).collect())?;
                self.compare()?;
            }
        }
        Ok(())
    }

    /// 用来称呼一个来源。
    pub fn label(&self, source: usize) -> String {
        let donor = &self.sites[source].donor;
        if donor.is_baseline() {
            cowwt_git_shim::lang::pick("热基线", "the warm baseline").to_owned()
        } else {
            donor.root.display().to_string()
        }
    }

    fn names(&self, caches: &[usize]) -> Vec<String> {
        caches.iter().map(|&i| self.caches[i].clone()).collect()
    }

    /// `source` 差在哪里。
    pub fn shortfall(&self, source: usize, found: &Shortfall) -> Cause {
        let is_partial = |i: &usize| self.facts.sources[source].caches[*i].state == State::Partial;
        let (partial, missing): (Vec<usize>, Vec<usize>) =
            found.missing.iter().partition(|i| is_partial(i));
        Cause::Worse {
            missing: self.names(&missing),
            partial: self.names(&partial),
            mismatched: self.names(&found.mismatched),
            older: self.names(&found.older),
        }
    }

    /// `source` 落选的原因。
    pub fn cause(&self, source: usize, reason: &Reason) -> Cause {
        match reason {
            Reason::Worse(found) => self.shortfall(source, found),
            other => Cause::Passed(other.clone()),
        }
    }

    /// 决定，并说明每个落选的来源为什么落选。
    pub fn decide(&self, intent: Intent, held: &[Held]) -> Decision {
        let made = cowwt_decide::decide(&self.facts, intent, held);
        if matches!(made.step, Step::Use(_) | Step::Stop(_)) {
            for (source, reason) in &made.losers {
                crate::ui::explain(&self.label(*source), &self.cause(*source, reason));
            }
        }
        made
    }

    /// 切换前后相比，不再带着、变旧、变得与锁文件不一致的缓存。
    pub fn losses(&self, source: usize, held: &Held) -> Shortfall {
        let mut facts = self.facts.clone();
        for (i, cache) in facts.sources[source].caches.iter_mut().enumerate() {
            if !held.brought.get(i).is_some_and(|b| *b) {
                *cache = Cache::ABSENT;
            }
        }
        cowwt_decide::shortfall(&facts, source)
    }
}
