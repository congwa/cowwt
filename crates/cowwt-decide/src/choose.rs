//! 决定用哪个来源。

use crate::facts::{Cache, Facts, Intent, Kind, Matching, Source, State, Status, Storage};
use crate::rank::{Rank, Rule};
use alloc::vec::Vec;

/// 一次最多要求细看这么多个来源。
pub const LOOK_AT_ONCE: usize = 4;
/// 一次命令最多采集这么多次。
const MAX_COPIES: usize = 2;

/// 手里的一份副本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub source: usize,
    /// 每一项缓存有没有带入，次序与 [`Facts::fits`] 相同。来源在采集途中失效时全部没有。
    /// 采集之后事实表里还会多出别处的缓存，它们不在其中，就是没有带入。
    pub brought: Vec<bool>,
}

/// 接下来做什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// 先细看这些来源，再决定一次。
    Look(Vec<usize>),
    /// 采集这个来源，把结果写回事实表后再决定一次。
    Capture(usize),
    /// 用手里的第几份副本。
    Use(usize),
    /// 不做。
    Stop(Refusal),
}

/// 不做的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// 没有可用的来源。
    NoSource,
    /// 没有一项缓存可带。
    NoCaches,
    /// 已是最新。
    UpToDate,
    /// 指定的来源不满足条件，原因在 [`Decision::losers`] 里。
    Unfit,
    /// 来源里有、这一次却没能带入的缓存，当前的热基线带着它们。
    Lost(Vec<usize>),
}

/// 一个来源为什么落选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Removing,
    Replaced,
    /// 不能零拷贝。
    Apart,
    /// 不是指定的那一个。
    NotNamed,
    /// 有没有提交的改动。
    Dirty,
    /// 分支还没有合并。
    Unmerged,
    /// 没有一项缓存可带。
    NoCaches,
    /// 不如当前的热基线。
    Worse(Shortfall),
    /// 没有比当前的热基线更好的内容。
    NothingNew,
    /// 按这一条规则排在选中的来源之后。
    Behind(Rule),
    /// 采集过，得到的缓存不比选中的好，或不再满足条件。
    FewerBrought,
}

/// 与当前的热基线相比，差在哪几项仍然有效的旧缓存上。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shortfall {
    /// 没有带着。
    pub missing: Vec<usize>,
    /// 带着，但与目标的锁文件冲突，不能带入。
    pub mismatched: Vec<usize>,
    /// 一致的项没有增多，这几项却更旧。
    pub older: Vec<usize>,
}

impl Shortfall {
    pub fn is_none(&self) -> bool {
        self.missing.is_empty() && self.mismatched.is_empty() && self.older.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub step: Step,
    /// 每个落选的来源与原因。要求细看时为空：还没有结论。
    pub losers: Vec<(usize, Reason)>,
}

/// 一个来源，或者由它采集到的副本。
#[derive(Clone, Copy)]
struct View<'a> {
    facts: &'a Facts,
    at: usize,
    brought: Option<&'a [bool]>,
}

impl<'a> View<'a> {
    fn source(facts: &'a Facts, at: usize) -> Self {
        Self {
            facts,
            at,
            brought: None,
        }
    }

    fn copy(facts: &'a Facts, held: &'a Held) -> Self {
        Self {
            facts,
            at: held.source,
            brought: Some(&held.brought),
        }
    }

    fn get(&self, cache: usize) -> &'a Cache {
        &self.facts.sources[self.at].caches[cache]
    }

    fn carries(&self, cache: usize) -> bool {
        match self.brought {
            Some(brought) => {
                let is_brought = brought.get(cache).is_some_and(|b| *b);
                is_brought && self.facts.carries(self.at, cache)
            }
            None => self.facts.carries(self.at, cache),
        }
    }

    /// 带着，却与目标的锁文件冲突。
    fn conflicts(&self, cache: usize) -> bool {
        let found = self.get(cache);
        found.state.is_carried() && found.matching == Matching::Conflicts
    }

    fn matches(&self, cache: usize) -> bool {
        self.carries(cache) && self.get(cache).matching == Matching::Same
    }

    fn count(&self) -> usize {
        self.all().filter(|&i| self.carries(i)).count()
    }

    /// 副本得到了多少，与 [`Rank::assured`] 比较。
    fn gained(&self) -> (usize, usize) {
        let matching = self.all().filter(|&i| self.matches(i)).count();
        (matching, self.count())
    }

    fn all(&self) -> core::ops::Range<usize> {
        0..self.facts.fits.len()
    }

    fn shortfall(&self, old: &View) -> Shortfall {
        let mut out = Shortfall::default();
        let valid = || old.all().filter(|&i| old.carries(i));
        let (mismatched, missing): (Vec<usize>, Vec<usize>) = valid()
            .filter(|&i| !self.carries(i))
            .partition(|&i| self.conflicts(i));
        (out.mismatched, out.missing) = (mismatched, missing);
        if !self.matches_more(old) {
            let older = |&i: &usize| self.carries(i) && self.get(i).changed < old.get(i).changed;
            out.older.extend(valid().filter(older));
        }
        out
    }

    /// 旧缓存里，与锁文件一致的更多：旧的有几项已经与锁文件冲突，它带着一致的。
    fn matches_more(&self, old: &View) -> bool {
        let count = |v: &View| {
            let kept = old.all().filter(|&i| old.carries(i) || old.conflicts(i));
            kept.filter(|&i| v.matches(i)).count()
        };
        count(self) > count(old)
    }

    /// 换成它至少有一项改进。`own` 为真时只看它自己变化过的缓存，从别处原样带来的不算。
    fn improves(&self, old: Option<&View>, own: bool) -> bool {
        let newer = |i: usize| match old.filter(|o| o.carries(i)) {
            Some(old) => self.get(i).changed > old.get(i).changed,
            None => true,
        };
        let mut all = self.all();
        old.is_some_and(|old| self.matches_more(old))
            || all.any(|i| self.carries(i) && (!own || self.get(i).own) && newer(i))
    }
}

/// `source` 与当前的热基线相比差在哪里。没有热基线时什么都不差。
pub fn shortfall(facts: &Facts, source: usize) -> Shortfall {
    facts.baseline().map_or_else(Shortfall::default, |b| {
        View::source(facts, source).shortfall(&View::source(facts, b))
    })
}

/// 接下来做什么。`held` 是已经采集到的副本，按采集的先后排列。
///
/// 调用方照着做：要求细看就补上事实，要求采集就把结果写回事实表并放进 `held`，
/// 然后再问一次，直到得出结论。最多采集两次。
pub fn decide(facts: &Facts, intent: Intent, held: &[Held]) -> Decision {
    let chooser = Chooser {
        facts,
        intent,
        held,
        old: facts.baseline().map(|at| View::source(facts, at)),
    };
    let step = match intent {
        Intent::Create | Intent::Fill => chooser.nearest(),
        Intent::Refresh => chooser.refresh(),
        Intent::HandOver(at) | Intent::Warm(at) | Intent::From(at) => chooser.named(at),
    };
    let losers = match step {
        Step::Look(_) => Vec::new(),
        _ => chooser.losers(&step),
    };
    Decision { step, losers }
}

struct Chooser<'a> {
    facts: &'a Facts,
    intent: Intent,
    held: &'a [Held],
    old: Option<View<'a>>,
}

impl Chooser<'_> {
    fn source(&self, at: usize) -> &Source {
        &self.facts.sources[at]
    }

    /// 不细看就说不准它有多好。
    fn is_vague(&self, at: usize) -> bool {
        let source = self.source(at);
        let vague = |i: usize| source.caches[i].state == State::Present;
        !source.detailed
            && (0..self.facts.fits.len()).any(|i| self.facts.carries(at, i) && vague(i))
    }

    /// 与其他来源无关的落选原因。
    fn barred(&self, at: usize) -> Option<Reason> {
        let source = self.source(at);
        match source.status {
            Status::Removing => return Some(Reason::Removing),
            Status::Replaced => return Some(Reason::Replaced),
            Status::Available => {}
        }
        // 能克隆时不挂载。
        let clones = |s: &Source| s.status == Status::Available && s.storage == Storage::Clone;
        let reachable = match (source.storage, self.intent) {
            (Storage::Clone, _) => true,
            (Storage::Mount, Intent::Create | Intent::Fill) => {
                !self.facts.sources.iter().any(clones)
            }
            (Storage::Copy, Intent::Warm(_) | Intent::Refresh | Intent::From(_)) => true,
            _ => false,
        };
        if !reachable {
            return Some(Reason::Apart);
        }
        let view = View::source(self.facts, at);
        match self.intent {
            Intent::Create => None,
            Intent::Fill => (view.count() == 0).then_some(Reason::NoCaches),
            Intent::HandOver(it) | Intent::Warm(it) | Intent::From(it) if it != at => {
                Some(Reason::NotNamed)
            }
            Intent::HandOver(_) if source.dirty => Some(Reason::Dirty),
            Intent::HandOver(_) if !source.merged => Some(Reason::Unmerged),
            _ => self.unfit(&view),
        }
    }

    /// 不满足更新热基线的条件；手里的副本也按同样的条件核对。
    fn unfit(&self, view: &View) -> Option<Reason> {
        let shortfall = |old: &View| view.shortfall(old);
        let worse = || {
            let found = self.old.as_ref().map(shortfall).unwrap_or_default();
            (!found.is_none()).then_some(Reason::Worse(found))
        };
        let improves = |own| view.improves(self.old.as_ref(), own);
        match self.intent {
            Intent::Create | Intent::Fill | Intent::From(_) => None,
            // 热基线自己作来源：该带的都带着就行。
            _ if self.source(view.at).kind == Kind::Baseline => worse(),
            Intent::Warm(_) => worse(),
            Intent::HandOver(_) => {
                worse().or_else(|| (!improves(true)).then_some(Reason::NothingNew))
            }
            Intent::Refresh => worse()
                .or_else(|| (!self.is_stale() && !improves(false)).then_some(Reason::NothingNew)),
        }
    }

    /// 当前的热基线需要重建：没有、源码落后，或带着已经放不进去的缓存。
    fn is_stale(&self) -> bool {
        self.old.is_none_or(|old| {
            let source = self.source(old.at);
            let carried = source.caches.iter().map(|c| c.state.is_carried());
            let useless = |(carried, fit): (bool, &crate::Fit)| carried && !fit.allows();
            !source.same_commit || carried.zip(&self.facts.fits).any(useless)
        })
    }

    /// 从 `pool` 里取排在最前的；还不能确定时给出要细看的来源。
    fn best(&self, pool: impl Iterator<Item = usize>) -> Option<Step> {
        let mut ranked: Vec<(usize, Rank)> =
            pool.map(|at| (at, Rank::of(self.facts, at))).collect();
        ranked.sort_unstable_by(|a, b| b.1.compare(&a.1).0);
        let vague: Vec<usize> = ranked
            .iter()
            .map(|(at, _)| *at)
            .take_while(|&at| self.is_vague(at))
            .take(LOOK_AT_ONCE)
            .collect();
        if vague.is_empty() {
            return ranked.first().map(|(at, _)| Step::Capture(*at));
        }
        Some(Step::Look(vague))
    }

    fn open(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.facts.sources.len()).filter(|&at| self.barred(at).is_none())
    }

    fn copy(&self, nth: usize) -> View<'_> {
        View::copy(self.facts, &self.held[nth])
    }

    /// 采集 `at` 有把握得到比第一份副本更好的。
    fn beats_first(&self, at: usize) -> bool {
        Rank::of(self.facts, at).assured() > self.copy(0).gained()
    }

    /// 两份副本里更好的那一份，不相上下时用第一份。
    fn better_copy(&self) -> usize {
        usize::from(self.copy(1).gained() > self.copy(0).gained())
    }

    /// 新建与补缓存。
    fn nearest(&self) -> Step {
        let is_fill = self.intent == Intent::Fill;
        let done = |nth: usize| {
            if is_fill && self.copy(nth).count() == 0 {
                Step::Stop(Refusal::NoCaches)
            } else {
                Step::Use(nth)
            }
        };
        match self.held {
            [] => self.best(self.open()).unwrap_or(Step::Stop(if is_fill {
                Refusal::NoCaches
            } else {
                Refusal::NoSource
            })),
            [first] => {
                let better = || {
                    self.open()
                        .filter(|&at| at != first.source && self.beats_first(at))
                };
                // 热基线不会变化，持有期间也不会消失。
                match self.old {
                    Some(old) if better().any(|at| at == old.at) => Step::Capture(old.at),
                    _ => self.best(better()).unwrap_or_else(|| done(0)),
                }
            }
            _ => done(self.better_copy()),
        }
    }

    /// 指定了来源的。
    fn named(&self, at: usize) -> Step {
        let involved = [Some(at), self.old.map(|old| old.at)];
        let vague: Vec<usize> = involved
            .into_iter()
            .flatten()
            .filter(|&at| self.is_vague(at))
            .collect();
        if !vague.is_empty() {
            return Step::Look(vague);
        }
        let Some(held) = self.held.first() else {
            return match self.barred(at) {
                Some(_) => Step::Stop(Refusal::Unfit),
                None => Step::Capture(at),
            };
        };
        let view = View::copy(self.facts, held);
        // 采集途中失效的，手里什么缓存都没有，也不能再作数。
        if self.source(at).status != Status::Available {
            return Step::Stop(Refusal::Unfit);
        }
        let lost: Vec<usize> = view
            .all()
            .filter(|&i| self.old.is_some_and(|old| old.carries(i)))
            .filter(|&i| self.facts.carries(at, i) && !view.carries(i))
            .collect();
        if !lost.is_empty() {
            return Step::Stop(Refusal::Lost(lost));
        }
        match self.unfit(&view) {
            Some(_) => Step::Stop(Refusal::Unfit),
            None => Step::Use(0),
        }
    }

    fn refresh(&self) -> Step {
        let vague: Vec<usize> = (0..self.facts.sources.len())
            .filter(|&at| self.source(at).status == Status::Available && self.is_vague(at))
            .take(LOOK_AT_ONCE)
            .collect();
        if !vague.is_empty() {
            return Step::Look(vague);
        }
        let good = |nth: usize| {
            let held = &self.held[nth];
            let alive = self.source(held.source).status == Status::Available;
            alive && self.unfit(&View::copy(self.facts, held)).is_none()
        };
        let itself = self.old.map(|old| old.at).filter(|&at| {
            let tried = self.held.iter().any(|h| h.source == at);
            self.is_stale() && !tried && self.barred(at).is_none()
        });
        let fallback = || match itself {
            Some(at) => Step::Capture(at),
            None if self.old.is_some() && !self.is_stale() => Step::Stop(Refusal::UpToDate),
            None if self.held.is_empty() => Step::Stop(Refusal::NoSource),
            None => Step::Stop(Refusal::Unfit),
        };
        let trees = || {
            self.open()
                .filter(|&at| self.source(at).kind == Kind::Worktree)
                .filter(|&at| self.held.iter().all(|h| h.source != at))
        };
        match self.held.len() {
            0 => self.best(trees()).unwrap_or_else(fallback),
            1 if good(0) => self
                .best(trees().filter(|&at| self.beats_first(at)))
                .unwrap_or(Step::Use(0)),
            1 if itself.is_some() => fallback(),
            1 => self.best(trees()).unwrap_or_else(fallback),
            _ => match (good(0), good(1)) {
                (true, true) => Step::Use(self.better_copy()),
                (true, false) => Step::Use(0),
                (false, true) => Step::Use(1),
                (false, false) if self.old.is_some() && !self.is_stale() => {
                    Step::Stop(Refusal::UpToDate)
                }
                (false, false) => Step::Stop(Refusal::Unfit),
            },
        }
    }

    fn losers(&self, step: &Step) -> Vec<(usize, Reason)> {
        debug_assert!(self.held.len() <= MAX_COPIES);
        let chosen = match step {
            Step::Capture(at) => Some(*at),
            Step::Use(nth) => Some(self.held[*nth].source),
            _ => None,
        };
        let rank = chosen.map(|at| Rank::of(self.facts, at));
        (0..self.facts.sources.len())
            .filter(|at| chosen != Some(*at))
            .map(|at| {
                let reason = self.barred(at).unwrap_or_else(|| {
                    if self.held.iter().any(|h| h.source == at) {
                        return Reason::FewerBrought;
                    }
                    match &rank {
                        Some(rank) => Reason::Behind(rank.compare(&Rank::of(self.facts, at)).1),
                        // 已是最新：热基线自己就是结论，其余的都没有更好。
                        None => Reason::NothingNew,
                    }
                });
                (at, reason)
            })
            .collect()
    }
}
