//! 事实的类型。一次命令里的判断都以事实表为准，由观察与采集填写。

use alloc::vec::Vec;

/// 文件系统记录的时间，纳秒。
pub type Time = i64;

/// 不知道什么时候变过的，视为最早。
pub const EARLIEST: Time = Time::MIN;

/// 一项缓存在某个来源里的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    /// 不存在，不是目录，或读不了。
    Absent,
    /// 目录里什么都没有。
    Empty,
    /// 有内容，还没有细看。
    Present,
    /// 看得出不完整，或无法确认完整：依赖没有装完，或装完之后又被改动过。
    Partial,
    /// 刚刚变化过，或构建工具正持有它的锁。
    Changing,
    /// 其余情况。热基线里的缓存总是完好。
    Intact,
}

impl State {
    /// 来源带着它。正在变化的先算带着，以采集结果为准。
    pub fn is_carried(self) -> bool {
        matches!(self, Self::Present | Self::Changing | Self::Intact)
    }
}

/// 一项缓存能不能放进目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fit {
    /// 目标的源码尚未写出，按可以放入参与决定。
    Unknown,
    /// 整个目录被忽略。
    Whole,
    /// 只有其中的内容被忽略，需要逐个文件判断。
    Partly,
    /// 会变成未跟踪文件。
    NotIgnored,
    /// 目标里已有同名内容。
    Occupied,
    /// 上级目录在目标里是链接或文件。
    Blocked,
    /// 不归目标管。
    Submodule,
    /// 上级目录不在检出结果里，也不匹配带斜杠的模式。
    Unreachable,
}

impl Fit {
    pub fn allows(self) -> bool {
        matches!(self, Self::Unknown | Self::Whole | Self::Partly)
    }

    /// 缓存所在的目录不在目标里。那里没有源码会用到它，少了它也不影响别的缓存。
    pub fn is_elsewhere(self) -> bool {
        matches!(self, Self::Blocked | Self::Submodule | Self::Unreachable)
    }
}

/// 缓存所依据的锁文件与目标提交里的是否一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Matching {
    Same,
    /// 没有可比的：目标提交里没有它的锁文件，或不是按锁文件安装的缓存。
    Free,
    /// 目标提交里有它的锁文件，而它依据的不是那一份，或不知道依据的是哪一份。
    Conflicts,
    /// 还没有细看，仍可能一致。
    Unsure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cache {
    pub state: State,
    /// 最近变化的时间；只对带着的缓存有意义。
    pub changed: Time,
    pub matching: Matching,
    /// 带入之后又变化过，或者根本不是带入的。
    pub own: bool,
}

impl Cache {
    pub const ABSENT: Self = Self {
        state: State::Absent,
        changed: EARLIEST,
        matching: Matching::Free,
        own: false,
    };

    /// 可以带入：内容完整，也没有与目标的锁文件冲突。
    pub fn is_usable(&self) -> bool {
        self.state.is_carried() && self.matching != Matching::Conflicts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Worktree,
    Baseline,
}

/// 磁盘上的一个对象。编号会被系统重复使用，因此还要带上只在建立时写一次的时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Object {
    pub dev: u64,
    pub ino: (u64, u64),
    /// 创建时间；文件系统不提供时为 0。
    pub born: Time,
}

/// 一个来源的身份：各部分全部相同才是同一个。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Identity {
    pub root: Object,
    /// 登记目录。主工作区与热基线是它们自己的 git 目录。
    pub registration: Object,
    /// 文件系统不提供创建时间时，登记里 `commondir` 的编号与修改时间。
    pub written: Option<(Object, Time)>,
}

/// 来源还能不能用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    Available,
    /// 登记目录里有移除标记。
    Removing,
    /// 原处已经不是当初观察的那一个。
    Replaced,
}

/// 内容怎样到达目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Storage {
    /// 写时复制。
    Clone,
    /// 叠加挂载，只有热基线可以。
    Mount,
    /// 完整拷贝，只在用户显式建立叠加用的热基线时使用。
    Copy,
    /// 不在同一个卷上，或文件系统没有这种能力。
    Apart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub kind: Kind,
    pub status: Status,
    pub storage: Storage,
    /// 就在目标提交上。
    pub same_commit: bool,
    /// 与目标提交之间不同的文件数；比较不了的视为最多。
    pub differs: usize,
    /// 有没有提交的改动。只在意图需要时读取，不知道时按有处理。
    pub dirty: bool,
    /// 分支已合并。只在意图需要时读取，不知道时按没有处理。
    pub merged: bool,
    /// 已经细看过。热基线总是细看过的。
    pub detailed: bool,
    /// 与 [`Facts::fits`] 一一对应。
    pub caches: Vec<Cache>,
}

/// 事实表。来源按 git 列出工作区的顺序排列，热基线可以在任意位置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// 每一项缓存能不能放进目标。
    pub fits: Vec<Fit>,
    pub sources: Vec<Source>,
}

impl Facts {
    /// 当前可用的热基线。
    pub fn baseline(&self) -> Option<usize> {
        self.sources
            .iter()
            .position(|s| s.kind == Kind::Baseline && s.status == Status::Available)
    }

    /// `source` 带着、可以带入并且放得进目标的缓存。
    pub fn carries(&self, source: usize, cache: usize) -> bool {
        self.fits[cache].allows() && self.sources[source].caches[cache].is_usable()
    }
}

/// 要做什么。带编号的只认指定的那个来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intent {
    /// 新建工作区。
    Create,
    /// 给已经检出的工作区补缓存。
    Fill,
    /// 移除工作区时自动移交。
    HandOver(usize),
    /// `remove --warm`。
    Warm(usize),
    /// `baseline refresh`。
    Refresh,
    /// `baseline refresh --from`。
    From(usize),
}
