//! 决定函数的穷举测试。
//!
//! 每项缓存带着自己的状态与时间，全部放在一起组合有上千亿种，所以按性质拆成三组，
//! 每组都穷举到底：排序只需两两比较；各意图的条件只看一个工作区与热基线；细看与重新
//! 决定把时间与是否一致固定下来，穷举任意的采集结果。

use cowwt_decide::*;
use std::thread;

const OLD: Time = 1;
const MID: Time = 2;
const NEW: Time = 3;
const TIMES: [Time; 3] = [OLD, MID, NEW];

fn cache(state: State, changed: Time, is_same: bool, own: bool) -> Cache {
    Cache {
        state,
        changed,
        matching: if is_same {
            Matching::Same
        } else {
            Matching::Free
        },
        own,
    }
}

/// 带着，却与目标的锁文件冲突。
fn conflicting(state: State, changed: Time, own: bool) -> Cache {
    Cache {
        matching: Matching::Conflicts,
        ..cache(state, changed, false, own)
    }
}

/// 没有装完的依赖。
fn partial() -> Cache {
    cache(State::Partial, NEW, false, true)
}

fn source(kind: Kind, caches: Vec<Cache>) -> Source {
    Source {
        kind,
        status: Status::Available,
        storage: Storage::Clone,
        same_commit: false,
        differs: 1,
        dirty: false,
        merged: true,
        detailed: true,
        caches,
    }
}

/// `states` 的每一种状态组合、时间与是否一致。目标里有没有它的锁文件（`is_bound`）对全部
/// 来源都一样：有时要么一致要么冲突，没有时都无从比较。
fn every(states: &[State], owns: &[bool], is_bound: bool) -> Vec<Cache> {
    let mut out = vec![Cache::ABSENT];
    for &state in states {
        for time in TIMES {
            for &own in owns {
                out.push(cache(state, time, is_bound, own));
                if is_bound {
                    out.push(conflicting(state, time, own));
                }
            }
        }
    }
    out
}

/// 工作区里的一项缓存可能的样子。
fn in_tree(owns: &[bool], is_bound: bool) -> Vec<Cache> {
    let mut out = every(&[State::Changing, State::Intact], owns, is_bound);
    out.extend([cache(State::Empty, OLD, false, true), partial()]);
    out
}

/// 把 `count` 个编号分给几个线程，汇总各自的计数。
fn spread(count: usize, work: impl Fn(usize) -> u64 + Sync) -> u64 {
    let threads = thread::available_parallelism().map_or(4, |n| n.get());
    let next = std::sync::atomic::AtomicUsize::new(0);
    thread::scope(|scope| {
        let run = || {
            let mut total = 0;
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= count {
                    return total;
                }
                total += work(i);
            }
        };
        let all: Vec<_> = (0..threads).map(|_| scope.spawn(run)).collect();
        all.into_iter().map(|t| t.join().unwrap()).sum()
    })
}

fn is_strict_subset(a: &[bool], b: &[bool]) -> bool {
    a != b && a.iter().zip(b).all(|(a, b)| !a || *b)
}

fn mask(facts: &Facts, at: usize, test: impl Fn(&Cache) -> bool) -> Vec<bool> {
    let caches = facts.sources[at].caches.iter().zip(&facts.fits);
    caches.map(|(c, fit)| fit.allows() && test(c)).collect()
}

// ---------------------------------------------------------------- 排序

/// 选中的不比另一个合格的来源明显更差。
fn check_order(facts: &Facts) {
    let decision = decide(facts, Intent::Create, &[]);
    let Step::Capture(chosen) = decision.step else {
        panic!("{facts:?}: {decision:?}");
    };
    let other = 1 - chosen;
    let intact = |at| mask(facts, at, |c| c.is_usable() && c.state == State::Intact);
    let changing = |at| mask(facts, at, |c| c.is_usable() && c.state == State::Changing);
    let same = |at| {
        mask(facts, at, |c| {
            c.state.is_carried() && c.matching == Matching::Same
        })
    };
    let context = || format!("{facts:?} 选了 {chosen}");
    assert!(
        !is_strict_subset(&same(chosen), &same(other)),
        "{}",
        context()
    );
    if same(chosen) == same(other) {
        assert!(
            !is_strict_subset(&intact(chosen), &intact(other)),
            "{}",
            context()
        );
        let alike = intact(chosen) == intact(other) && changing(chosen) == changing(other);
        let differs = |at: usize| facts.sources[at].differs;
        if alike && differs(chosen) == differs(other) {
            let carried: Vec<usize> = (0..facts.fits.len())
                .filter(|&i| facts.carries(chosen, i))
                .collect();
            let time = |at: usize, i: usize| facts.sources[at].caches[i].changed;
            let never_newer = carried.iter().all(|&i| time(chosen, i) <= time(other, i));
            let some_older = carried.iter().any(|&i| time(chosen, i) < time(other, i));
            assert!(!(never_newer && some_older), "{}", context());
        }
    }
    assert_eq!(decision.losers.len(), 1, "{}", context());
    assert!(
        matches!(decision.losers[0], (at, Reason::Behind(_)) if at == other),
        "{}: {decision:?}",
        context()
    );
}

#[test]
fn the_chosen_source_is_never_plainly_worse() {
    let good = cache(State::Intact, MID, true, true);
    let mut total = 0;
    for kind in [Kind::Worktree, Kind::Baseline] {
        // 放不进目标的一项，两边是什么都一样，只取一种。
        let mut pairs = vec![(Fit::NotIgnored, good, good)];
        for is_bound in [false, true] {
            let tree = in_tree(&[true], is_bound);
            let second = match kind {
                Kind::Worktree => tree.clone(),
                Kind::Baseline => every(&[State::Intact], &[true], is_bound),
            };
            for a in &tree {
                pairs.extend(second.iter().map(|b| (Fit::Whole, *a, *b)));
            }
        }
        total += spread(pairs.len(), |i| {
            let mut facts = Facts {
                fits: vec![Fit::Whole; 3],
                sources: vec![
                    source(Kind::Worktree, vec![Cache::ABSENT; 3]),
                    source(kind, vec![Cache::ABSENT; 3]),
                ],
            };
            let set = |facts: &mut Facts, at: usize, pair: &(Fit, Cache, Cache)| {
                facts.fits[at] = pair.0;
                facts.sources[0].caches[at] = pair.1;
                facts.sources[1].caches[at] = pair.2;
            };
            set(&mut facts, 0, &pairs[i]);
            let mut count = 0;
            for b in &pairs {
                set(&mut facts, 1, b);
                for c in &pairs {
                    set(&mut facts, 2, c);
                    for (mine, other) in [(1, 1), (0, 1), (1, 0)] {
                        facts.sources[0].differs = mine;
                        facts.sources[1].differs = other;
                        check_order(&facts);
                        count += 1;
                    }
                }
            }
            count
        });
    }
    println!("{total} 种");
    assert!(total > 20_000_000);
}

// ---------------------------------------------------------------- 各意图的条件

/// 把 `at` 的缓存带进新的一代之后的热基线。
fn switched(facts: &Facts, at: usize) -> Source {
    let caches = (0..facts.fits.len()).map(|i| {
        let from = facts.sources[at].caches[i];
        if facts.carries(at, i) {
            Cache {
                state: State::Intact,
                ..from
            }
        } else {
            Cache::ABSENT
        }
    });
    Source {
        same_commit: true,
        differs: 0,
        ..source(Kind::Baseline, caches.collect())
    }
}

/// 换成来源 0 之后，热基线没有变差。
fn check_not_worse(facts: &Facts, needs_gain: bool) {
    let (tree, old) = (&facts.sources[0].caches, &facts.sources[1].caches);
    let is_same = |c: &Cache| c.matching == Matching::Same;
    let valid: Vec<usize> = (0..old.len()).filter(|&i| facts.carries(1, i)).collect();
    let context = || format!("{facts:?}");
    let is_usable = |c: &Cache| c.is_usable();
    // 旧缓存与锁文件冲突时已经没有用处，换成一致的也是改进。
    let count = |caches: &[Cache]| {
        let kept = (0..old.len()).filter(|&i| facts.fits[i].allows() && old[i].state.is_carried());
        let same = kept.filter(|&i| is_usable(&caches[i]) && is_same(&caches[i]));
        same.count()
    };
    let (mine, theirs) = (count(tree), count(old));
    for &i in &valid {
        assert!(facts.carries(0, i), "少了第 {i} 项: {}", context());
        assert!(
            is_same(&tree[i]) || !is_same(&old[i]),
            "第 {i} 项变得不一致: {}",
            context()
        );
        assert!(
            mine > theirs || tree[i].changed >= old[i].changed,
            "第 {i} 项变旧: {}",
            context()
        );
    }
    if needs_gain {
        let gains = |i: usize| {
            facts.carries(0, i)
                && tree[i].own
                && (!facts.carries(1, i) || tree[i].changed > old[i].changed)
        };
        assert!(
            mine > theirs || (0..tree.len()).any(gains),
            "没有改进: {}",
            context()
        );
    }
}

/// 热基线不需要重建时，刷新换成来源 0 至少要有一项改进。与自动移交不同，不要求这一项
/// 在带入之后变化过。
fn check_refresh_gains(facts: &Facts) {
    let (tree, old) = (&facts.sources[0], &facts.sources[1]);
    let all = 0..facts.fits.len();
    let has = |source: &Source, i: usize| source.caches[i].state.is_carried();
    let usable = |source: &Source, i: usize| source.caches[i].is_usable();
    let fits = |i: usize| facts.fits[i].allows();
    let needs_rebuild = !old.same_commit || all.clone().any(|i| has(old, i) && !fits(i));
    if needs_rebuild {
        return;
    }
    let same = |source: &Source| {
        let valid = all.clone().filter(|&i| has(old, i) && fits(i));
        valid
            .filter(|&i| usable(source, i) && source.caches[i].matching == Matching::Same)
            .count()
    };
    let gains = |i: usize| {
        let newer = tree.caches[i].changed > old.caches[i].changed;
        fits(i) && usable(tree, i) && (!usable(old, i) || newer)
    };
    assert!(
        same(tree) > same(old) || all.clone().any(gains),
        "刷新没有改进: {facts:?}"
    );
}

/// 默认分支不变时，两份内容不能轮流替换对方。
fn check_one_way(facts: &Facts, intent: Intent) {
    // 换过去之后，原来那一份以工作区的身份再来一次。
    let before = Source {
        kind: Kind::Worktree,
        caches: facts.sources[1]
            .caches
            .iter()
            .map(|c| Cache { own: true, ..*c })
            .collect(),
        ..facts.sources[1].clone()
    };
    let back = Facts {
        fits: facts.fits.clone(),
        sources: vec![before, switched(facts, 0)],
    };
    // 热基线的源码已经在默认分支上，所以只会因为缓存更好才换回来。
    let step = decide(&back, intent, &[]).step;
    assert_ne!(step, Step::Capture(0), "{facts:?}\n换回 {back:?}");
}

#[test]
fn the_baseline_never_gets_worse() {
    let mut pairs = Vec::new();
    for is_bound in [false, true] {
        let old = every(&[State::Intact], &[false], is_bound);
        for a in &in_tree(&[false, true], is_bound) {
            for b in &old {
                pairs.push((Fit::Whole, *a, *b));
            }
        }
    }
    // 旧缓存放不进默认分支时不再有效；此时两边是什么都一样，各取一种。
    let good = cache(State::Intact, NEW, true, true);
    for b in [Cache::ABSENT, cache(State::Intact, OLD, true, false)] {
        pairs.push((Fit::NotIgnored, good, b));
    }
    let total = spread(pairs.len(), |i| {
        let mut facts = Facts {
            fits: vec![Fit::Whole; 3],
            sources: vec![
                source(Kind::Worktree, vec![Cache::ABSENT; 3]),
                Source {
                    same_commit: true,
                    ..source(Kind::Baseline, vec![Cache::ABSENT; 3])
                },
            ],
        };
        let set = |facts: &mut Facts, at: usize, pair: &(Fit, Cache, Cache)| {
            facts.fits[at] = pair.0;
            facts.sources[0].caches[at] = pair.1;
            facts.sources[1].caches[at] = pair.2;
        };
        set(&mut facts, 0, &pairs[i]);
        let mut count = 0;
        for b in &pairs {
            set(&mut facts, 1, b);
            for c in &pairs {
                set(&mut facts, 2, c);
                check_intents(&facts);
                count += 1;
            }
        }
        count
    });
    println!("{total} 种");
    assert!(total > 7_000_000);
}

fn check_intents(facts: &Facts) {
    for intent in [Intent::HandOver(0), Intent::Warm(0), Intent::Refresh] {
        let decision = decide(facts, intent, &[]);
        let context = || format!("{intent:?} {facts:?}\n{decision:?}");
        match decision.step {
            Step::Capture(0) => {
                check_not_worse(facts, matches!(intent, Intent::HandOver(_)));
                if intent == Intent::Refresh {
                    check_refresh_gains(facts);
                }
                // `--warm` 每次都照做，不要求有改进，也就谈不上来回切换。
                if !matches!(intent, Intent::Warm(_)) {
                    check_one_way(facts, intent);
                }
            }
            Step::Capture(1) => {
                assert_eq!(intent, Intent::Refresh, "{}", context());
                // 只有带着已经放不进去的缓存时才需要重建自己。
                let useless = |i: usize| {
                    facts.sources[1].caches[i].state.is_carried() && !facts.fits[i].allows()
                };
                assert!((0..3).any(useless), "{}", context());
            }
            Step::Stop(Refusal::UpToDate) => assert_eq!(intent, Intent::Refresh),
            Step::Stop(Refusal::Unfit) => {
                assert_ne!(intent, Intent::Refresh);
                let reason = &decision.losers.iter().find(|(at, _)| *at == 0).unwrap().1;
                assert!(
                    matches!(reason, Reason::Worse(_) | Reason::NothingNew),
                    "{}",
                    context()
                );
            }
            _ => panic!("{}", context()),
        }
        let chosen = matches!(decision.step, Step::Capture(_));
        assert_eq!(
            decision.losers.len(),
            2 - usize::from(chosen),
            "{}",
            context()
        );
    }
    // 明确指定来源时不受这些条件限制。
    assert_eq!(decide(facts, Intent::From(0), &[]).step, Step::Capture(0));
}

/// 来源里有、却没能带入的缓存，当前一代带着时仍然不切换。
#[test]
fn what_was_not_brought_is_never_given_up() {
    let states = [State::Changing, State::Intact];
    for bits in 0u32..1 << 9 {
        let bit = |i: u32| bits >> i & 1 == 1;
        let has = |at: u32| {
            (0..3).map(move |i| {
                if bit(at + i) {
                    cache(states[(i % 2) as usize], NEW, false, true)
                } else {
                    Cache::ABSENT
                }
            })
        };
        let (tree, brought): (Vec<Cache>, Vec<bool>) =
            has(0).zip((0..3).map(|i| bit(i) && bit(6 + i))).unzip();
        let old: Vec<Cache> = has(3)
            .map(|c| match c.state {
                State::Absent => c,
                _ => cache(State::Intact, OLD, false, false),
            })
            .collect();
        let lost: Vec<usize> = (0..3)
            .filter(|&i| old[i].state.is_carried() && tree[i].state.is_carried() && !brought[i])
            .collect();
        let missing = (0..3).any(|i| old[i].state.is_carried() && !brought[i]);
        let gains = brought.contains(&true);
        let facts = Facts {
            fits: vec![Fit::Whole; 3],
            sources: vec![source(Kind::Worktree, tree), source(Kind::Baseline, old)],
        };
        let held = [Held { source: 0, brought }];
        for (intent, kept) in [
            (Intent::From(0), lost.is_empty()),
            (Intent::Warm(0), !missing),
            (Intent::HandOver(0), !missing && gains),
        ] {
            let step = decide(&facts, intent, &held).step;
            assert_eq!(step == Step::Use(0), kept, "{intent:?} {facts:?} {step:?}");
            if intent == Intent::From(0) && !kept {
                assert_eq!(step, Step::Stop(Refusal::Lost(lost.clone())));
            }
        }
    }
}

// ---------------------------------------------------------------- 细看与重新决定

/// 采集某个来源会得到什么。
#[derive(Clone, Copy, Debug)]
enum Outcome {
    /// 来源在途中失效。
    Gone,
    /// 每一位表示那一项能不能带入。
    Brought(usize),
}

/// 观察时看到的样子：没有细看的只知道有没有内容。
fn glimpse(facts: &Facts, fits_known: bool) -> Facts {
    let mut out = facts.clone();
    if !fits_known {
        out.fits.fill(Fit::Unknown);
    }
    for source in &mut out.sources {
        if source.kind == Kind::Baseline {
            continue;
        }
        source.detailed = false;
        for cache in &mut source.caches {
            if cache.state.is_carried() || cache.state == State::Partial {
                *cache = Cache {
                    state: State::Present,
                    changed: EARLIEST,
                    matching: Matching::Unsure,
                    own: false,
                };
            }
        }
    }
    out
}

struct Ran {
    /// 依次采集了哪些来源。
    captured: Vec<usize>,
    held: Vec<Held>,
    last: Decision,
}

/// 只留下前 `count` 项缓存，其余的还没有发现。
fn known(mut facts: Facts, count: usize) -> Facts {
    facts.fits.truncate(count);
    for source in &mut facts.sources {
        source.caches.truncate(count);
    }
    facts
}

/// 又发现一项缓存。没有细看的来源只看得出它有没有内容。
fn discover_one(truth: &Facts, facts: &mut Facts) {
    let i = facts.fits.len();
    if i == truth.fits.len() {
        return;
    }
    facts.fits.push(truth.fits[i]);
    let glimpsed = glimpse(truth, true);
    let sources = facts.sources.iter_mut().enumerate();
    for (at, source) in sources {
        let from = if source.detailed { truth } else { &glimpsed };
        source.caches.push(from.sources[at].caches[i]);
    }
}

/// 照着决定一步步做完。`truth` 是真实情况，`facts` 是一开始看到的；其中少了的缓存，
/// 每次采集之后发现一项。
fn run(truth: &Facts, mut facts: Facts, intent: Intent, outcomes: &[Outcome]) -> Ran {
    let mut held: Vec<Held> = Vec::new();
    let mut captured = Vec::new();
    for _ in 0..200 {
        let decision = decide(&facts, intent, &held);
        match &decision.step {
            Step::Look(list) => {
                assert!(!list.is_empty() && list.len() <= LOOK_AT_ONCE);
                for &at in list {
                    assert!(!facts.sources[at].detailed, "重复细看");
                    let failed = facts.sources[at].caches.clone();
                    facts.sources[at] = Source {
                        status: facts.sources[at].status,
                        ..truth.sources[at].clone()
                    };
                    facts.sources[at].caches.truncate(failed.len());
                    if captured.contains(&at) {
                        facts.sources[at].caches = failed;
                    }
                }
            }
            &Step::Capture(at) => {
                assert!(!captured.contains(&at), "重复采集");
                captured.push(at);
                assert!(captured.len() <= 2, "采集超过两次");
                let real = &truth.sources[at].caches;
                let mut brought = vec![false; facts.fits.len()];
                match outcomes[at] {
                    Outcome::Gone => facts.sources[at].status = Status::Removing,
                    Outcome::Brought(bits) => {
                        for (i, brought) in brought.iter_mut().enumerate() {
                            *brought =
                                real[i].is_usable() && truth.fits[i].allows() && bits >> i & 1 == 1;
                            if real[i].is_usable() && !*brought {
                                facts.sources[at].caches[i].state = State::Changing;
                            }
                        }
                    }
                }
                held.push(Held {
                    source: at,
                    brought,
                });
                // 合成之后就知道各项能不能放入了。
                let count = facts.fits.len();
                facts.fits.copy_from_slice(&truth.fits[..count]);
                discover_one(truth, &mut facts);
            }
            _ => {
                return Ran {
                    captured,
                    held,
                    last: decision,
                }
            }
        }
    }
    panic!("没有结束: {facts:?}");
}

/// `late` 为真时，最后一项缓存在第一次采集之后才发现。
fn check_run(truth: &Facts, intent: Intent, fits_known: bool, late: bool, outcomes: &[Outcome]) {
    let mut whole = truth.clone();
    if !fits_known {
        whole.fits.fill(Fit::Unknown);
    }
    let count = truth.fits.len() - usize::from(late);
    let start = |facts| run(truth, known(facts, count), intent, outcomes);
    let full = start(whole);
    let quick = start(glimpse(truth, fits_known));
    let context = || format!("{intent:?} {fits_known} {late} {outcomes:?} {truth:?}");
    assert_eq!(full.captured, quick.captured, "分层细看: {}", context());
    assert_eq!(full.last.step, quick.last.step, "分层细看: {}", context());

    let nth = match full.last.step {
        Step::Use(nth) => nth,
        Step::Stop(_) => {
            // 一项都带不了时，热基线也没有可带的。
            let count = if full.captured.is_empty() {
                count
            } else {
                truth.fits.len()
            };
            for (at, source) in truth.sources.iter().enumerate() {
                if source.kind == Kind::Baseline {
                    let any = (0..count).any(|i| truth.carries(at, i));
                    assert!(!any, "{}", context());
                }
            }
            return;
        }
        _ => unreachable!(),
    };
    // 与锁文件一致的项数，以及总共的项数。
    let gained = |source: usize, brought: &[bool]| {
        let all = brought.iter().zip(&truth.sources[source].caches);
        let got = all.filter(|(b, _)| **b).map(|(_, cache)| cache);
        let same = got.clone().filter(|c| c.matching == Matching::Same);
        (same.count(), got.count())
    };
    let last = &full.held[nth];
    let most = gained(last.source, &last.brought);
    let others = full.held.iter().map(|h| gained(h.source, &h.brought));
    assert!(others.max() <= Some(most), "重来变差: {}", context());
    let baseline = truth.sources.iter().position(|s| s.kind == Kind::Baseline);
    // 采集过热基线的，上面已经比较过；它的记录里没有的，不会后来才发现。
    if let Some(at) = baseline.filter(|at| !full.captured.contains(at)) {
        let has: Vec<bool> = (0..truth.fits.len())
            .map(|i| truth.carries(at, i))
            .collect();
        assert!(most >= gained(at, &has), "不如热基线: {}", context());
    }
    let losers = full.last.losers.iter().map(|(at, _)| *at);
    let all: Vec<usize> = (0..truth.sources.len())
        .filter(|at| *at != last.source)
        .collect();
    assert_eq!(losers.collect::<Vec<_>>(), all, "{}", context());
}

#[test]
fn looking_closer_and_starting_over_never_make_it_worse() {
    let states = [
        Cache::ABSENT,
        cache(State::Empty, MID, false, true),
        partial(),
        conflicting(State::Intact, MID, true),
        cache(State::Changing, MID, true, true),
        cache(State::Intact, MID, true, true),
    ];
    let trees: Vec<Vec<Cache>> = (0..36)
        .map(|n| vec![states[n % 6], states[n / 6]])
        .collect();
    let fits = [Fit::Whole, Fit::NotIgnored];
    let results = || {
        let brought = (0..4).map(Outcome::Brought);
        std::iter::once(Outcome::Gone).chain(brought)
    };
    let mut total = 0u64;
    for (first, second) in trees.iter().flat_map(|a| trees.iter().map(move |b| (a, b))) {
        // 热基线没有、有第一项、有第二项、两项都有，或者整个不存在。
        for old in 0..5 {
            let mut sources = vec![
                source(Kind::Worktree, first.clone()),
                source(Kind::Worktree, second.clone()),
            ];
            if old < 4 {
                let has = |bit: usize| match old >> bit & 1 {
                    1 => cache(State::Intact, MID, true, false),
                    _ => Cache::ABSENT,
                };
                sources.push(source(Kind::Baseline, vec![has(0), has(1)]));
            }
            for (a, b) in fits.iter().flat_map(|a| fits.iter().map(move |b| (a, b))) {
                let truth = Facts {
                    fits: vec![*a, *b],
                    sources: sources.clone(),
                };
                for one in results() {
                    for two in results() {
                        // 热基线不会变化，持有期间也不会消失。
                        let outcomes = [one, two, Outcome::Brought(3)];
                        for (intent, known) in [
                            (Intent::Create, false),
                            (Intent::Create, true),
                            (Intent::Fill, true),
                        ] {
                            for late in [false, true] {
                                check_run(&truth, intent, known, late, &outcomes);
                                total += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{total} 种");
    assert!(total > 400_000);
}

/// 固定种子的伪随机数，结果可重现。
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[test]
fn many_worktrees_are_all_considered() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let both = [false, true];
    let tree = both.map(|is_bound| in_tree(&[true], is_bound));
    let old = both.map(|is_bound| every(&[State::Intact], &[false], is_bound));
    for _ in 0..20_000 {
        let bound = [0; 3].map(|_| random.below(2));
        let mut pick = |from: &[Vec<Cache>; 2]| -> Vec<Cache> {
            let of = |i: usize| &from[bound[i]];
            (0..3).map(|i| of(i)[random.below(of(i).len())]).collect()
        };
        let mut trees: Vec<Vec<Cache>> = (0..32).map(|_| pick(&tree)).collect();
        let kept = pick(&old);
        let mut sources: Vec<Source> = trees
            .drain(..)
            .map(|caches| Source {
                differs: random.below(3),
                ..source(Kind::Worktree, caches)
            })
            .collect();
        if random.below(2) == 0 {
            sources.push(source(Kind::Baseline, kept));
        }
        let fits = (0..3)
            .map(|_| [Fit::Whole, Fit::Partly, Fit::Whole, Fit::Blocked][random.below(4)])
            .collect();
        let outcomes: Vec<Outcome> = sources
            .iter()
            .map(|s| match random.below(4) {
                _ if s.kind == Kind::Baseline => Outcome::Brought(7),
                0 => Outcome::Gone,
                _ => Outcome::Brought(random.below(8)),
            })
            .collect();
        let truth = Facts { fits, sources };
        let known = random.below(2) == 0;
        let late = random.below(2) == 0;
        check_run(&truth, Intent::Create, known, late, &outcomes);
    }
}

/// 采集之后才发现的缓存，不在先前那几份副本的清单里：算没有带入，不会越界。
#[test]
fn caches_discovered_later_were_not_brought() {
    let good = cache(State::Intact, MID, true, true);
    let fits = vec![Fit::Whole; 3];
    let held = [
        Held {
            source: 0,
            brought: vec![true, false],
        },
        Held {
            source: 1,
            brought: vec![true, true],
        },
    ];
    let facts = Facts {
        fits,
        sources: vec![
            source(Kind::Worktree, vec![good, good, Cache::ABSENT]),
            source(Kind::Worktree, vec![good; 3]),
            source(Kind::Baseline, vec![good; 3]),
        ],
    };
    let step = |intent, held: &[Held]| decide(&facts, intent, held).step;
    for intent in [Intent::Create, Intent::Fill] {
        assert_eq!(step(intent, &held[..1]), Step::Capture(2));
        assert_eq!(step(intent, &held), Step::Use(1));
    }
    // 热基线带着的那一项，这份副本没有。
    assert_eq!(
        step(Intent::Warm(1), &held[1..]),
        Step::Stop(Refusal::Lost(vec![2]))
    );
    step(Intent::Refresh, &held[..1]);
    step(Intent::Refresh, &held);
}

/// 刚装完依赖，或者开发服务器正在写 `.next`：依赖与锁文件一致的来源不输给带着旧依赖的
/// 热基线；采集时丢了 `.next` 也一样。
#[test]
fn matching_dependencies_come_before_quiet_ones() {
    let (nm, next) = (0, 1);
    // 一个分支还在用旧的锁文件时，热基线的依赖对它是一致的；对别的分支是冲突的。
    let stale = vec![
        conflicting(State::Intact, OLD, false),
        cache(State::Intact, OLD, false, false),
    ];
    for (deps, built) in [
        (State::Changing, State::Intact),
        (State::Intact, State::Changing),
        (State::Changing, State::Changing),
    ] {
        let mut facts = Facts {
            fits: vec![Fit::Whole; 2],
            sources: vec![
                source(
                    Kind::Worktree,
                    vec![cache(deps, NEW, true, true), cache(built, NEW, false, true)],
                ),
                source(Kind::Baseline, stale.clone()),
            ],
        };
        let decision = decide(&facts, Intent::Create, &[]);
        assert_eq!(decision.step, Step::Capture(0));
        assert_eq!(decision.losers, [(1, Reason::Behind(Rule::Matching))]);
        let held = |brought: [bool; 2]| {
            [Held {
                source: 0,
                brought: brought.to_vec(),
            }]
        };
        facts.sources[0].caches[next].state = State::Changing;
        let step = |facts: &Facts, held: &[Held]| decide(facts, Intent::Create, held).step;
        assert_eq!(step(&facts, &held([true, false])), Step::Use(0));
        // 依赖自己没能带入时，热基线里冲突的也不能顶替，一致的才行。
        facts.sources[0].caches[nm].state = State::Changing;
        assert_eq!(step(&facts, &held([false, true])), Step::Use(0));
        facts.sources[1].caches[nm].matching = Matching::Same;
        assert_eq!(step(&facts, &held([false, true])), Step::Capture(1));
    }
}

/// 刷新在任意采集结果下都有结论，得到的一代总是满足条件。
#[test]
fn refreshing_ends_with_something_no_worse() {
    let both = [false, true];
    let tree = both.map(|is_bound| in_tree(&[true], is_bound));
    let old = both.map(|is_bound| every(&[State::Intact], &[false], is_bound));
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    for _ in 0..200_000 {
        let bound = [0; 2].map(|_| random.below(2));
        let mut pick = |from: &[Vec<Cache>; 2]| -> Vec<Cache> {
            let of = |i: usize| &from[bound[i]];
            (0..2).map(|i| of(i)[random.below(of(i).len())]).collect()
        };
        let mut sources = vec![
            source(Kind::Worktree, pick(&tree)),
            source(Kind::Worktree, pick(&tree)),
        ];
        let caches = pick(&old);
        sources.push(Source {
            same_commit: random.below(2) == 0,
            ..source(Kind::Baseline, caches)
        });
        let truth = Facts {
            fits: (0..2)
                .map(|_| [Fit::Whole, Fit::Whole, Fit::NotIgnored][random.below(3)])
                .collect(),
            sources,
        };
        let mut outcome = || match random.below(5) {
            0 => Outcome::Gone,
            n => Outcome::Brought(n - 1),
        };
        let outcomes = [outcome(), outcome(), Outcome::Brought(3)];
        let ran = run(&truth, truth.clone(), Intent::Refresh, &outcomes);
        let Step::Use(nth) = ran.last.step else {
            assert_eq!(ran.last.step, Step::Stop(Refusal::UpToDate), "{truth:?}");
            assert!(truth.sources[2].same_commit, "{truth:?}");
            continue;
        };
        let held = &ran.held[nth];
        for (i, brought) in held.brought.iter().enumerate() {
            assert!(
                !truth.carries(2, i) || *brought,
                "少了第 {i} 项: {truth:?} {outcomes:?}"
            );
        }
    }
}

/// 不能参与的来源各有各的原因。
#[test]
fn unusable_sources_say_why() {
    let good = source(Kind::Worktree, vec![cache(State::Intact, NEW, true, true)]);
    let with = |change: &dyn Fn(&mut Source)| {
        let mut it = good.clone();
        change(&mut it);
        it
    };
    let sources = vec![
        with(&|s| s.status = Status::Removing),
        with(&|s| s.status = Status::Replaced),
        with(&|s| s.storage = Storage::Apart),
        good.clone(),
    ];
    let facts = Facts {
        fits: vec![Fit::Unknown],
        sources,
    };
    let decision = decide(&facts, Intent::Create, &[]);
    assert_eq!(decision.step, Step::Capture(3));
    assert_eq!(
        decision.losers,
        [
            (0, Reason::Removing),
            (1, Reason::Replaced),
            (2, Reason::Apart)
        ]
    );
    for (change, reason) in [
        (
            (&|s: &mut Source| s.dirty = true) as &dyn Fn(&mut Source),
            Reason::Dirty,
        ),
        (&|s| s.merged = false, Reason::Unmerged),
        (&|s| s.storage = Storage::Copy, Reason::Apart),
    ] {
        let facts = Facts {
            fits: vec![Fit::Whole],
            sources: vec![with(change), good.clone()],
        };
        let decision = decide(&facts, Intent::HandOver(0), &[]);
        assert_eq!(decision.step, Step::Stop(Refusal::Unfit));
        assert_eq!(decision.losers, [(0, reason), (1, Reason::NotNamed)]);
    }
}

/// 叠加挂载只在一个能克隆的来源都没有时使用。
#[test]
fn mounting_is_the_last_resort() {
    let one = cache(State::Intact, NEW, true, true);
    let mount = Source {
        storage: Storage::Mount,
        ..source(Kind::Baseline, vec![one])
    };
    let tree = |storage| Source {
        storage,
        ..source(Kind::Worktree, vec![Cache::ABSENT])
    };
    let step = |storage| {
        let facts = Facts {
            fits: vec![Fit::Whole],
            sources: vec![tree(storage), mount.clone()],
        };
        decide(&facts, Intent::Create, &[]).step
    };
    assert_eq!(step(Storage::Clone), Step::Capture(0));
    assert_eq!(step(Storage::Apart), Step::Capture(1));
}

/// 没装完的，以及与目标的锁文件冲突的，在任何意图下都不会带入，也不会用来更新热基线。
#[test]
fn what_cannot_be_trusted_is_never_brought() {
    for bad in [partial(), conflicting(State::Intact, NEW, true)] {
        let good = cache(State::Intact, OLD, true, false);
        let facts = |old: Vec<Cache>| Facts {
            fits: vec![Fit::Whole],
            sources: vec![
                source(Kind::Worktree, vec![bad]),
                source(Kind::Baseline, old),
            ],
        };
        let some = facts(vec![good]);
        for intent in [Intent::Create, Intent::Fill] {
            assert_eq!(decide(&some, intent, &[]).step, Step::Capture(1));
        }
        for intent in [Intent::HandOver(0), Intent::Warm(0)] {
            let step = decide(&some, intent, &[]).step;
            assert_eq!(step, Step::Stop(Refusal::Unfit), "{intent:?}");
        }
        // 只有它自己时，宁可什么都不带。
        let mut alone = facts(Vec::new());
        alone.sources.truncate(1);
        let step = |intent| decide(&alone, intent, &[]).step;
        assert_eq!(step(Intent::Fill), Step::Stop(Refusal::NoCaches));
        assert_eq!(step(Intent::HandOver(0)), Step::Stop(Refusal::Unfit));
    }
}
