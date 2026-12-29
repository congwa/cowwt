//! 排序，对全部意图相同。

use crate::facts::{Facts, Kind, Matching, State, Time};
use alloc::vec::Vec;
use core::cmp::{Ordering, Reverse};

/// 分出先后的那一条规则，次序就是比较的次序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    /// 与目标的锁文件一致的项数，多的优先，变化中的也算。放在最前：少几项缓存只是重新
    /// 生成，装错版本的依赖却看不出来。
    Matching,
    /// 完好并且放得进的项数，多的优先。
    Intact,
    /// 变化中的项数，多的优先。
    Changing,
    /// 源码差异，少的优先。
    Differs,
    /// 从最旧的一项比起，晚的优先。
    Times,
    /// 热基线优先，然后按列出的顺序。
    Order,
}

/// 一个来源最多能有多好。没有细看的按各项完好、时间最晚、仍可能一致的都一致计算，
/// 所以它只会高估：排在最前的若已经细看过，结果就确定了。
pub(crate) struct Rank {
    matching: usize,
    intact: usize,
    changing: usize,
    /// 完好的缓存里与锁文件一致的项数。
    settled: usize,
    differs: Reverse<usize>,
    /// 从旧到新。
    times: Vec<Time>,
    order: (bool, Reverse<usize>),
}

impl Rank {
    pub fn of(facts: &Facts, at: usize) -> Self {
        let source = &facts.sources[at];
        let mut out = Self {
            matching: 0,
            intact: 0,
            changing: 0,
            settled: 0,
            differs: Reverse(source.differs),
            times: Vec::new(),
            order: (source.kind == Kind::Baseline, Reverse(at)),
        };
        for (cache, fit) in source.caches.iter().zip(&facts.fits) {
            if !fit.allows() || !cache.state.is_carried() {
                continue;
            }
            let (count, time) = match cache.state {
                State::Changing => (&mut out.changing, cache.changed),
                State::Present => (&mut out.intact, Time::MAX),
                _ => (&mut out.intact, cache.changed),
            };
            *count += 1;
            let matches = usize::from(cache.matching != Matching::Differs);
            out.matching += matches;
            if cache.state != State::Changing {
                out.settled += matches;
            }
            out.times.push(time);
        }
        out.times.sort_unstable();
        out
    }

    /// 不算变化中的，采集它有把握得到多少：与锁文件一致的项数，以及总共的项数。
    pub fn assured(&self) -> (usize, usize) {
        (self.settled, self.intact)
    }

    /// 更好的更大；相等只会是同一个来源。不相等时给出分出先后的规则。
    pub fn compare(&self, other: &Self) -> (Ordering, Rule) {
        let steps = [
            (self.matching.cmp(&other.matching), Rule::Matching),
            (self.intact.cmp(&other.intact), Rule::Intact),
            (self.changing.cmp(&other.changing), Rule::Changing),
            (self.differs.cmp(&other.differs), Rule::Differs),
            // 走到这里时两边的项数相同。
            (self.times.cmp(&other.times), Rule::Times),
        ];
        steps
            .into_iter()
            .find(|(order, _)| order.is_ne())
            .unwrap_or((self.order.cmp(&other.order), Rule::Order))
    }
}
