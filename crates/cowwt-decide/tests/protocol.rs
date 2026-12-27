//! 协议模型：每个原子步骤对应一次磁盘或锁操作，穷举全部交错顺序。
//!
//! 两个模型都要证明自己查得出问题：依次去掉一条规则，必须找到反例。

use cowwt_decide::protocol::*;
use cowwt_decide::*;
use std::collections::HashMap;

// ---------------------------------------------------------------- 先后

/// 被去掉的规则。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Without {
    Nothing,
    CachesFirst,
    WholeCheck,
    WholeCheckAgain,
    FillCondition,
    PinUntilConfirmed,
    CleaningWithoutLock,
    BaselineSecond,
    RecordAfterPin,
}

/// 内容的版本与修改时间。
type Item = (u8, u8);

/// 来源工作区：一个源文件、依赖，以及由这两者构建的产物。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Tree {
    source: Item,
    deps: Item,
    /// 构建时用的源文件与依赖的版本，以及构建的时间。
    built: (u8, u8, u8),
    clock: u8,
}

/// 目标提交里源文件的版本。
const TARGET: u8 = 0;

impl Tree {
    fn edits(self) -> [Self; 4] {
        let clock = self.clock + 1;
        let next = Self { clock, ..self };
        let source = self.source.0;
        [
            // 编辑与还原。
            Self {
                source: (if source == TARGET { 1 } else { TARGET }, clock),
                ..next
            },
            Self {
                source: (if source == 2 { 1 } else { 2 }, clock),
                ..next
            },
            Self {
                deps: (1 - self.deps.0, clock),
                ..next
            },
            Self {
                built: (source, self.deps.0, clock),
                ..next
            },
        ]
    }

    fn tick(&mut self) -> u8 {
        self.clock += 1;
        self.clock
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    List,
    Scan,
    CloneDeps,
    CloneBuilt,
    /// 找出变化过的缓存，记下它们此刻的样子。
    Notice,
    /// 只重新克隆这些。
    Again,
    Rescan,
    CloneSource,
    CheckSource,
    Git,
    Register,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Copied {
    registered: u8,
    listed: Item,
    scanned: (Item, (u8, u8, u8)),
    source: Option<Item>,
    deps: Option<Item>,
    built: Option<(u8, u8, u8)>,
}

/// 执行一步。
fn apply(op: Op, tree: &mut Tree, out: &mut Copied, is_fill: bool, without: Without) {
    match op {
        Op::Register => out.registered = tree.tick(),
        Op::List => out.listed = tree.source,
        Op::Scan => out.scanned = (tree.deps, tree.built),
        Op::CloneDeps => out.deps = Some(tree.deps),
        Op::CloneBuilt => out.built = Some(tree.built),
        Op::Notice => {
            if out.scanned.0 != tree.deps {
                out.deps = None;
                out.scanned.0 = tree.deps;
            }
            if out.scanned.1 != tree.built {
                out.built = None;
                out.scanned.1 = tree.built;
            }
        }
        Op::Again => {
            let once = without == Without::WholeCheckAgain;
            out.deps.get_or_insert(tree.deps);
            out.built.get_or_insert(tree.built);
            if once {
                // 只核对重新克隆的，没有变过的不再看。
                out.scanned = (tree.deps, tree.built);
            }
        }
        Op::Rescan => {
            if without == Without::WholeCheckAgain {
                return;
            }
            let steady = without == Without::WholeCheck;
            if !steady && out.scanned.0 != tree.deps {
                out.deps = None;
            }
            if !steady && out.scanned.1 != tree.built {
                out.built = None;
            }
            if is_fill && without != Without::FillCondition {
                let stays = |time: u8| predates_checkout(time.into(), out.registered.into());
                out.deps = out.deps.filter(|d| stays(d.1));
                out.built = out.built.filter(|b| stays(b.2));
            }
        }
        Op::CloneSource => out.source = Some(tree.source),
        Op::CheckSource => {
            let same = tree.source == out.listed && out.listed.0 == TARGET;
            out.source = out.source.filter(|_| same);
        }
        Op::Git => {
            let now = tree.tick();
            out.source.get_or_insert((TARGET, now));
        }
    }
}

/// 产物与源文件或所依赖的缓存内容不同时，后者一定更晚。
fn is_matched(out: &Copied) -> bool {
    let Some((source, deps, built)) = out.built else {
        return true;
    };
    let later = |item: Option<Item>, used: u8| item.is_none_or(|i| i.0 == used || i.1 > built);
    later(out.source, source) && later(out.deps, deps)
}

/// 返回交错的数量与错配的数量。
fn interleave(ops: &[Op], edits: usize, is_fill: bool, without: Without) -> (u64, u64) {
    struct Walk<'a> {
        ops: &'a [Op],
        is_fill: bool,
        without: Without,
        seen: (u64, u64),
    }
    fn go(w: &mut Walk, at: usize, edits: usize, tree: Tree, out: Copied) {
        if edits > 0 {
            for next in tree.edits() {
                go(w, at, edits - 1, next, out);
            }
        }
        let Some(op) = w.ops.get(at) else {
            w.seen.0 += 1;
            w.seen.1 += u64::from(!is_matched(&out));
            return;
        };
        let (mut tree, mut out) = (tree, out);
        apply(*op, &mut tree, &mut out, w.is_fill, w.without);
        go(w, at + 1, edits, tree, out);
    }
    let mut walk = Walk {
        ops,
        is_fill,
        without,
        seen: (0, 0),
    };
    let start = Tree {
        source: (TARGET, 1),
        deps: (0, 2),
        built: (TARGET, 0, 3),
        clock: 3,
    };
    go(&mut walk, 0, edits, start, Copied::default());
    walk.seen
}

/// 新建与重建热基线的步骤相同。
const ADD: [Op; 8] = [
    Op::List,
    Op::Scan,
    Op::CloneDeps,
    Op::CloneBuilt,
    Op::Rescan,
    Op::CloneSource,
    Op::CheckSource,
    Op::Git,
];
/// 第一次核对时有缓存变过，又没有别的来源带着它。
const ADD_AGAIN: [Op; 10] = [
    Op::List,
    Op::Scan,
    Op::CloneDeps,
    Op::CloneBuilt,
    Op::Notice,
    Op::Again,
    Op::Rescan,
    Op::CloneSource,
    Op::CheckSource,
    Op::Git,
];
const SOURCE_FIRST: [Op; 8] = [
    Op::List,
    Op::CloneSource,
    Op::CheckSource,
    Op::Git,
    Op::Scan,
    Op::CloneDeps,
    Op::CloneBuilt,
    Op::Rescan,
];
const FILL: [Op; 6] = [
    Op::Register,
    Op::Git,
    Op::Scan,
    Op::CloneDeps,
    Op::CloneBuilt,
    Op::Rescan,
];
const EDITS: usize = 5;

#[test]
fn products_are_never_newer_than_what_they_do_not_match() {
    for (ops, is_fill) in [
        (&ADD[..], false),
        (&ADD_AGAIN[..], false),
        (&FILL[..], true),
    ] {
        let (all, bad) = interleave(ops, EDITS, is_fill, Without::Nothing);
        assert!(all > 90_000, "{all}");
        assert_eq!(bad, 0, "{ops:?}: {all}");
    }
}

#[test]
fn every_ordering_rule_is_needed() {
    let bad = |ops, is_fill, without| interleave(ops, EDITS, is_fill, without).1;
    assert!(bad(&SOURCE_FIRST, false, Without::CachesFirst) > 0);
    assert!(bad(&ADD, false, Without::WholeCheck) > 0);
    assert!(bad(&ADD_AGAIN, false, Without::WholeCheckAgain) > 0);
    assert!(bad(&FILL, true, Without::FillCondition) > 0);
}

// ---------------------------------------------------------------- 并发

const CREATOR: u8 = 0;
/// 建立者复核失败就换一个新的代号，最多换这么多次：清理方各自只会碰上它一次。
const NAMES: u8 = 3;
const GENS: usize = 2 + 2 * NAMES as usize;
const READS: u8 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
enum Content {
    Gone,
    Partial,
    Full,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
struct Lock {
    shared: u8,
    exclusive: u8,
}

/// 一代热基线。0 号是旧代，1 号是当前一代，其余由两个移除命令建立。代号从不重复使用，
/// 所以每一代最多只有过一个 `.pin`。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Gen {
    dir: Content,
    /// 路径上此刻有没有 `.pin`。被删除之后，打开着它的人仍然能锁住它。
    pin: bool,
    lock: Lock,
    time: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Leaf {
    registered: bool,
    marked: bool,
    content: Content,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct World {
    gens: [Gen; GENS],
    record: u8,
    rebuild: Option<u8>,
    leaves: [Leaf; 2],
    creator: Creator,
    removers: [Remover; 2],
}

/// 共享持有当前一代的过程。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Reading {
    Record { left: u8 },
    Open { gen: u8, left: u8 },
    Lock { gen: u8, left: u8 },
    Check { gen: u8, left: u8 },
    Held { gen: u8 },
    None,
}

const START: Reading = Reading::Record { left: READS };

/// 副本里的缓存。
type Bag = Option<Content>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Doing {
    /// 依次看两个工作区：先看标记，再看内容。
    Mark(u8),
    Look(u8),
    Baseline,
    Decide,
    Clone(u8),
    Verify(u8, Content),
    Confirm(u8, Bag),
    Done(Bag),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Creator {
    doing: Doing,
    reading: Reading,
    /// 看到的状态；`None` 表示正在移除或已经不在。
    seen: [Option<Content>; 2],
    held: [Option<(u8, Bag)>; 2],
}

/// 清理旧代的进度。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Cleaning {
    /// 列出的、还没有处理的各代。
    listed: u8,
    /// 是重建结束时的清理，否则是命令开头的。
    finishing: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Work {
    /// 清理旧代：先一次列完，再逐个处理。
    List {
        finishing: bool,
    },
    Next(Cleaning),
    Lock(u8, Cleaning),
    Check(u8, Cleaning),
    Remove(u8, Cleaning),
    RemovePin(u8, Cleaning),
    Free(u8, Cleaning),
    Rebuild,
    Baseline,
    /// 以下各步带着已经换过几次代号。
    MakePin(u8),
    LockPin(u8),
    CheckPin(u8),
    MakeDir(u8),
    Fill(u8),
    Switch(u8),
    FreePin(u8),
    FreeRebuild,
    Mark,
    Delete,
    Unregister,
    Done,
    Dead,
}

impl Work {
    /// 还在命令开头的清理里。
    fn is_tidying(self) -> bool {
        match self {
            Self::List { finishing } => !finishing,
            Self::Next(c)
            | Self::Lock(_, c)
            | Self::Check(_, c)
            | Self::Remove(_, c)
            | Self::RemovePin(_, c)
            | Self::Free(_, c) => !c.finishing,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Remover {
    work: Work,
    reading: Reading,
}

/// 违反了哪一条。
type Broke = &'static str;

impl World {
    fn new() -> Self {
        let gen = |dir, pin, time| Gen {
            dir,
            pin,
            lock: Lock::default(),
            time,
        };
        let leaf = Leaf {
            registered: true,
            marked: false,
            content: Content::Full,
        };
        let remover = Remover {
            work: Work::List { finishing: false },
            reading: START,
        };
        Self {
            gens: std::array::from_fn(|i| match i {
                0 | 1 => gen(Content::Full, true, i as u8),
                _ => gen(Content::Gone, false, 0),
            }),
            record: 1,
            rebuild: None,
            leaves: [leaf; 2],
            creator: Creator {
                doing: Doing::Mark(0),
                reading: START,
                seen: [None; 2],
                held: [None; 2],
            },
            removers: [remover; 2],
        }
    }

    fn lock(&mut self, gen: u8) -> &mut Lock {
        &mut self.gens[usize::from(gen)].lock
    }

    /// 取得或放开共享锁的一步。返回下一步。
    fn read(&mut self, me: u8, at: Reading, without: Without) -> Reading {
        let retry = |left: u8| match left {
            1 => Reading::None,
            n => Reading::Record { left: n - 1 },
        };
        match at {
            Reading::Record { left } => Reading::Open {
                gen: self.record,
                left,
            },
            Reading::Open { gen, left } => match self.gens[usize::from(gen)].pin {
                true => Reading::Lock { gen, left },
                false => retry(left),
            },
            Reading::Lock { gen, left } => {
                let is_current = self.record == gen;
                let lock = self.lock(gen);
                if lock.exclusive != 0 {
                    // 清理方正要发现它已是当前一代，两步之内就会放开。程序在两次尝试之间
                    // 稍停片刻，这里等它走完。
                    return if is_current { at } else { retry(left) };
                }
                lock.shared |= 1 << me;
                Reading::Check { gen, left }
            }
            Reading::Check { gen, left } => {
                let found = self.gens[usize::from(gen)];
                let is_current = self.record == gen || without == Without::RecordAfterPin;
                if is_pinned(found.pin, found.dir != Content::Gone, is_current) {
                    return Reading::Held { gen };
                }
                self.lock(gen).shared &= !(1 << me);
                retry(left)
            }
            settled => settled,
        }
    }

    fn let_go(&mut self, me: u8, reading: &mut Reading) {
        if let Reading::Held { gen } | Reading::Check { gen, .. } = *reading {
            self.lock(gen).shared &= !(1 << me);
        }
        *reading = Reading::None;
    }
}

fn cache(state: State, changed: u8) -> Cache {
    Cache {
        state,
        changed: changed.into(),
        matching: Matching::Same,
        own: true,
    }
}

fn source(kind: Kind, status: Status, state: State, time: u8) -> Source {
    Source {
        kind,
        status,
        storage: Storage::Clone,
        same_commit: false,
        differs: 0,
        dirty: false,
        merged: true,
        detailed: true,
        caches: vec![cache(state, time)],
    }
}

/// 缓存最近变化的时间：第二个工作区的更新，两个都比热基线新。
const TIMES: [u8; 2] = [2, 3];

/// 残缺的目录与完整的在观察时分不出来。
fn looks(content: Content) -> State {
    match content {
        Content::Gone => State::Absent,
        _ => State::Intact,
    }
}

impl Creator {
    fn facts(&self, world: &World) -> Facts {
        let mut sources = Vec::new();
        for (seen, time) in self.seen.iter().zip(TIMES) {
            let status = if seen.is_some() {
                Status::Available
            } else {
                Status::Removing
            };
            let state = seen.map_or(State::Absent, looks);
            sources.push(source(Kind::Worktree, status, state, time));
        }
        if let Reading::Held { gen, .. } = self.reading {
            let time = world.gens[usize::from(gen)].time;
            sources.push(source(
                Kind::Baseline,
                Status::Available,
                State::Intact,
                time,
            ));
        } else {
            sources.push(source(Kind::Baseline, Status::Replaced, State::Absent, 0));
        }
        Facts {
            fits: vec![Fit::Unknown],
            sources,
        }
    }
}

/// 新建走一步。已经结束时返回 `None`。
fn create(world: &World, without: Without) -> Option<World> {
    let mut next = *world;
    let mut me = world.creator;
    match me.doing {
        Doing::Mark(i) => {
            let leaf = world.leaves[usize::from(i)];
            let usable = leaf.registered && !leaf.marked;
            me.seen[usize::from(i)] = usable.then_some(Content::Gone);
            me.doing = if usable {
                Doing::Look(i)
            } else {
                after_leaf(i)
            };
        }
        Doing::Look(i) => {
            me.seen[usize::from(i)] = Some(world.leaves[usize::from(i)].content);
            me.doing = after_leaf(i);
        }
        Doing::Baseline => {
            me.reading = next.read(CREATOR, me.reading, without);
            if matches!(me.reading, Reading::Held { .. } | Reading::None) {
                me.doing = Doing::Decide;
            }
        }
        Doing::Decide => {
            let held: Vec<Held> = me
                .held
                .iter()
                .flatten()
                .map(|(at, bag)| Held {
                    source: usize::from(*at),
                    brought: vec![bag.is_some()],
                })
                .collect();
            let facts = me.facts(world);
            let mut step = decide(&facts, Intent::Create, &held).step;
            if without == Without::BaselineSecond && step == Step::Capture(2) && held.len() == 1 {
                // 换成先用另一个工作区。
                let other = 1 - held[0].source;
                if facts.carries(other, 0) && facts.sources[other].status == Status::Available {
                    step = Step::Capture(other);
                }
            }
            me.doing = match step {
                Step::Capture(at) => {
                    if without == Without::PinUntilConfirmed {
                        if let Reading::Held { gen } = me.reading {
                            next.lock(gen).shared &= !(1 << CREATOR);
                        }
                    }
                    Doing::Clone(at as u8)
                }
                Step::Use(nth) => Doing::Done(me.held[nth].and_then(|h| h.1)),
                other => unreachable!("{other:?}"),
            };
        }
        Doing::Clone(at) => me.doing = Doing::Verify(at, world.content(&me, at)),
        Doing::Verify(at, had) => {
            let same = world.content(&me, at) == had && had != Content::Gone;
            me.doing = Doing::Confirm(at, same.then_some(had));
        }
        Doing::Confirm(at, bag) => {
            let passed = if at == 2 {
                confirm_generation(world.content(&me, at) != Content::Gone, Record::Current)
            } else {
                let leaf = world.leaves[usize::from(at)];
                let id = identity();
                confirm_worktree(&id, leaf.registered.then_some(&id), leaf.marked)
            };
            let bag = bag.filter(|_| passed.is_ok());
            let nth = usize::from(me.held[0].is_some());
            me.held[nth] = Some((at, bag));
            if bag.is_some() || nth == 1 {
                me.doing = Doing::Decide;
            } else {
                // 重新看移除标记与热基线。
                next.let_go(CREATOR, &mut me.reading);
                me.reading = START;
                me.doing = Doing::Mark(0);
            }
        }
        Doing::Done(_) => return None,
    }
    if matches!(me.doing, Doing::Done(_)) {
        next.let_go(CREATOR, &mut me.reading);
        // 结束之后，途中看到过什么都不再重要。
        me.seen = [None; 2];
        me.held = [None; 2];
    }
    next.creator = me;
    Some(next)
}

fn identity() -> Identity {
    let object = Object {
        dev: 1,
        ino: (0, 1),
        born: 1,
    };
    Identity {
        root: object,
        registration: object,
        written: None,
    }
}

fn after_leaf(i: u8) -> Doing {
    if i == 0 {
        Doing::Mark(1)
    } else {
        Doing::Baseline
    }
}

impl World {
    fn content(&self, me: &Creator, at: u8) -> Content {
        match (at, me.reading) {
            (2, Reading::Held { gen, .. }) => self.gens[usize::from(gen)].dir,
            (2, _) => Content::Gone,
            _ => self.leaves[usize::from(at)].content,
        }
    }
}

/// 第 `n` 个移除命令走一步。
fn remove(world: &World, n: usize, without: Without) -> Result<Option<World>, Broke> {
    let mut next = *world;
    let mut me = world.removers[n];
    let id = n as u8 + 1;
    let name = |tried: u8| 2 + n as u8 + 2 * tried;
    let locked_cleaning = without == Without::CleaningWithoutLock;
    me.work = match me.work {
        Work::List { finishing } => {
            if locked_cleaning && !finishing && world.rebuild.is_none() {
                next.rebuild = Some(id);
            }
            let there = |i: &usize| world.gens[*i].pin && usize::from(world.record) != *i;
            let listed = (0..GENS).filter(there).fold(0, |bits, i| bits | 1 << i);
            Work::Next(Cleaning { listed, finishing })
        }
        Work::Next(c) if c.listed == 0 => {
            if c.finishing {
                Work::FreeRebuild
            } else {
                if locked_cleaning && world.rebuild == Some(id) {
                    next.rebuild = None;
                }
                Work::Rebuild
            }
        }
        Work::Next(c) => {
            let gen = c.listed.trailing_zeros() as u8;
            let listed = c.listed & !(1 << gen);
            Work::Lock(gen, Cleaning { listed, ..c })
        }
        Work::Lock(gen, c) => {
            let lock = next.lock(gen);
            let is_busy = lock.shared | lock.exclusive != 0;
            let pin = if is_busy { Pin::Busy } else { Pin::Taken };
            if may_clean(pin, false, false, false) {
                lock.exclusive = id;
                Work::Check(gen, c)
            } else {
                Work::Next(c)
            }
        }
        Work::Check(gen, c) => {
            // 打开之后可能已经被另一个清理方删掉。
            let at_path = world.gens[usize::from(gen)].pin;
            if at_path && may_clean(Pin::Taken, world.record == gen, false, false) {
                Work::Remove(gen, c)
            } else {
                Work::Free(gen, c)
            }
        }
        Work::Remove(gen, c) => {
            let old = world.gens[usize::from(gen)];
            if old.dir != Content::Gone {
                if world.record == gen {
                    return Err("删除了当前一代");
                }
                if old.lock.shared != 0 {
                    return Err("删除了正在读取或正在建立的一代");
                }
            }
            let dir = &mut next.gens[usize::from(gen)].dir;
            if old.dir == Content::Full {
                *dir = Content::Partial;
                Work::Remove(gen, c)
            } else {
                *dir = Content::Gone;
                Work::RemovePin(gen, c)
            }
        }
        Work::RemovePin(gen, c) => {
            next.gens[usize::from(gen)].pin = false;
            Work::Free(gen, c)
        }
        Work::Free(gen, c) => {
            next.lock(gen).exclusive = 0;
            Work::Next(c)
        }
        Work::Rebuild => match world.rebuild {
            None => {
                next.rebuild = Some(id);
                Work::Baseline
            }
            Some(other) if world.removers[usize::from(other) - 1].work.is_tidying() => {
                return Err("因为别人正在清理而放弃移交");
            }
            Some(_) => Work::Mark,
        },
        Work::Baseline => {
            me.reading = next.read(id, me.reading, without);
            match me.reading {
                Reading::Held { gen, .. } => {
                    let time = world.gens[usize::from(gen)].time;
                    let facts = Facts {
                        fits: vec![Fit::Whole],
                        sources: vec![
                            source(
                                Kind::Worktree,
                                Status::Available,
                                looks(world.leaves[n].content),
                                TIMES[n],
                            ),
                            source(Kind::Baseline, Status::Available, State::Intact, time),
                        ],
                    };
                    next.let_go(id, &mut me.reading);
                    match decide(&facts, Intent::HandOver(0), &[]).step {
                        Step::Capture(0) => Work::MakePin(0),
                        _ => Work::FreeRebuild,
                    }
                }
                Reading::None => return Err("读不到一直存在的热基线"),
                _ => Work::Baseline,
            }
        }
        Work::MakePin(tried) => {
            next.gens[usize::from(name(tried))].pin = true;
            Work::LockPin(tried)
        }
        Work::LockPin(tried) => {
            let lock = next.lock(name(tried));
            if lock.exclusive == 0 {
                lock.shared |= 1 << id;
                Work::CheckPin(tried)
            } else {
                Work::MakePin(tried + 1)
            }
        }
        Work::CheckPin(tried) => {
            if world.gens[usize::from(name(tried))].pin {
                Work::MakeDir(tried)
            } else {
                next.lock(name(tried)).shared = 0;
                Work::MakePin(tried + 1)
            }
        }
        Work::MakeDir(tried) => {
            next.gens[usize::from(name(tried))].dir = Content::Partial;
            Work::Fill(tried)
        }
        Work::Fill(tried) => {
            let gen = &mut next.gens[usize::from(name(tried))];
            gen.dir = world.leaves[n].content;
            gen.time = TIMES[n];
            Work::Switch(tried)
        }
        Work::Switch(tried) => {
            let gen = world.gens[usize::from(name(tried))];
            if !may_switch(&Step::Use(0), gen.pin, gen.dir != Content::Gone) {
                return Err("建立期间 .pin 或目录不见了");
            }
            next.record = name(tried);
            Work::FreePin(tried)
        }
        Work::FreePin(tried) => {
            next.lock(name(tried)).shared = 0;
            Work::List { finishing: true }
        }
        Work::FreeRebuild => {
            if next.rebuild == Some(id) {
                next.rebuild = None;
            }
            Work::Mark
        }
        Work::Mark => {
            next.leaves[n].marked = true;
            Work::Delete
        }
        Work::Delete => match world.leaves[n].content {
            Content::Full => {
                next.leaves[n].content = Content::Partial;
                Work::Delete
            }
            _ => {
                next.leaves[n].content = Content::Gone;
                Work::Unregister
            }
        },
        Work::Unregister => {
            next.leaves[n].registered = false;
            next.leaves[n].marked = false;
            Work::Done
        }
        Work::Done | Work::Dead => return Ok(None),
    };
    next.removers[n] = me;
    Ok(Some(next))
}

/// 强制终止：锁随进程放开，其余保持原样。
fn kill(world: &World, n: usize) -> Option<World> {
    if matches!(world.removers[n].work, Work::Done | Work::Dead) {
        return None;
    }
    let id = n as u8 + 1;
    let mut next = *world;
    for lock in next.gens.iter_mut().map(|g| &mut g.lock) {
        lock.shared &= !(1 << id);
        if lock.exclusive == id {
            lock.exclusive = 0;
        }
    }
    if next.rebuild == Some(id) {
        next.rebuild = None;
    }
    next.removers[n] = Remover {
        work: Work::Dead,
        reading: Reading::None,
    };
    Some(next)
}

/// 新工作区与当前一代此刻有没有问题。
fn check(world: &World) -> Result<(), Broke> {
    if world.gens[usize::from(world.record)].dir != Content::Full {
        return Err("当前一代不完整");
    }
    match world.creator.doing {
        Doing::Done(None) => Err("热基线一直有缓存，新工作区却没有"),
        Doing::Done(Some(bag)) if bag != Content::Full => Err("带入了残缺的缓存"),
        _ => Ok(()),
    }
}

/// 走遍所有交错，返回到过的状态数；遇到违反时返回它与最短的经过。
fn explore(without: Without) -> Result<usize, (Broke, String)> {
    let start = World::new();
    // 每个状态是由哪一步到达的。
    let mut from = HashMap::from([(start, None)]);
    let mut level = vec![start];
    while !level.is_empty() {
        let mut below = Vec::new();
        for world in level {
            let mut found = vec![Ok(create(&world, without))];
            for n in 0..2 {
                found.push(remove(&world, n, without));
                found.push(Ok(kill(&world, n)));
            }
            let mut broke = check(&world).err();
            let stuck = |s: &Result<Option<World>, Broke>| !matches!(s, Ok(Some(n)) if *n != world);
            if !matches!(world.creator.doing, Doing::Done(_)) && found.iter().all(stuck) {
                broke = Some("新建卡住了");
            }
            for step in found {
                match step {
                    Ok(Some(next)) => {
                        from.entry(next).or_insert_with(|| {
                            below.push(next);
                            Some(world)
                        });
                    }
                    Ok(None) => {}
                    Err(e) => broke = Some(e),
                }
            }
            if let Some(broke) = broke {
                return Err((broke, story(&from, world)));
            }
        }
        level = below;
    }
    Ok(from.len())
}

/// 从头到 `end` 的经过，每行一步。
fn story(from: &HashMap<World, Option<World>>, end: World) -> String {
    let mut path = vec![end];
    while let Some(Some(before)) = path.last().and_then(|w| from.get(w)) {
        path.push(*before);
    }
    path.reverse();
    let steps = path.windows(2).map(|pair| {
        let (a, b) = (&pair[0], &pair[1]);
        if a.creator != b.creator {
            return format!("新建 {:?} {:?}", a.creator.doing, a.creator.reading);
        }
        let n = usize::from(a.removers[0] == b.removers[0]);
        format!(
            "移除{n} {:?} -> {:?}",
            a.removers[n].work, b.removers[n].work
        )
    });
    steps.collect::<Vec<_>>().join("\n")
}

#[test]
fn concurrent_commands_never_lose_the_caches() {
    let states = explore(Without::Nothing).unwrap_or_else(|(e, story)| panic!("{e}\n{story}"));
    println!("{states} 种状态");
    assert!(states > 10_000);
}

#[test]
fn every_concurrency_rule_is_needed() {
    for (without, expected) in [
        (
            Without::PinUntilConfirmed,
            "热基线一直有缓存，新工作区却没有",
        ),
        (Without::CleaningWithoutLock, "因为别人正在清理而放弃移交"),
        (Without::BaselineSecond, "热基线一直有缓存，新工作区却没有"),
        (Without::RecordAfterPin, "带入了残缺的缓存"),
    ] {
        let found = explore(without);
        let broke = found.as_ref().err().map(|(broke, _)| *broke);
        assert_eq!(broke, Some(expected), "去掉 {without:?}: {found:?}");
    }
}
