//! 几个命令同时运行时的判断：采集到的能不能要、热基线能不能切换、旧代能不能清理。
//!
//! 程序与 `tests/protocol.rs` 里的模型共用这些函数，两者不会各走各的。

use crate::choose::Step;
use crate::facts::{Identity, Time};

/// 采集结束时为什么不能要。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Broken {
    /// 出现了移除标记，内容可能已经删掉一部分。
    Removing,
    /// 原处已经不是采集开始时的那一个。
    Replaced,
    /// 这一代热基线已经被清理，或不再是当前的格式。
    Cleaned,
}

/// 来源是工作区时的确认。`now` 是此刻原处的身份，读不出来为 `None`。
pub fn confirm_worktree(
    before: &Identity,
    now: Option<&Identity>,
    marked: bool,
) -> Result<(), Broken> {
    if now != Some(before) {
        Err(Broken::Replaced)
    } else if marked {
        Err(Broken::Removing)
    } else {
        Ok(())
    }
}

/// `baseline.json` 此刻的样子。它指向哪一代不重要：切换到别的一代之后，被持有的这一代
/// 仍然完整。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Record {
    Current,
    /// 旧格式：旧版本的程序改写过它，而旧版本清理时不看 `.pin`。
    Foreign,
    Missing,
}

/// 来源是热基线时的确认，在放开 `.pin` 之前进行。
pub fn confirm_generation(dir_exists: bool, record: Record) -> Result<(), Broken> {
    match (dir_exists, record) {
        (true, Record::Current) => Ok(()),
        _ => Err(Broken::Cleaned),
    }
}

/// 共享持有 `.pin` 之后，它是不是真的保护着这一代。
///
/// - 清理方在打开与加锁之间删掉过这个文件时，锁住的是一个已经没有名字的文件；
/// - 清理方删到一半被强制终止时，文件与残缺的目录都还在。清理只针对不是当前的代，代号
///   从不重复使用，所以持有之后 `baseline.json` 仍指向它，就说明从来没有人动过它。
pub fn is_pinned(lock_at_path: bool, dir_exists: bool, is_current: bool) -> bool {
    lock_at_path && dir_exists && is_current
}

/// 能不能切换到刚建好的一代：决定采用这份副本，并且它的 `.pin` 与目录一直在原处。
pub fn may_switch(step: &Step, lock_at_path: bool, dir_exists: bool) -> bool {
    matches!(step, Step::Use(_)) && lock_at_path && dir_exists
}

/// 清理方对某一代的 `.pin` 立即尝试独占的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pin {
    Taken,
    /// 仍在读取或正在建立。
    Busy,
    /// 没有这个文件，只可能是 0.2.0 留下的一代。
    Missing,
    Unopenable,
}

/// 能不能清理一代。`is_current` 与 `is_mounted` 要在拿到 `.pin` 之后读取；`has_rebuild_lock`
/// 只在没有 `.pin` 时需要，0.2.0 用它保护读取与重建。
pub fn may_clean(pin: Pin, is_current: bool, is_mounted: bool, has_rebuild_lock: bool) -> bool {
    let is_free = match pin {
        Pin::Taken => true,
        Pin::Missing => has_rebuild_lock,
        Pin::Busy | Pin::Unopenable => false,
    };
    is_free && !is_current && !is_mounted
}

/// 补缓存时源码早已由 git 写出。缓存里只要有文件不早于登记建立的时间，它就可能由
/// 之后改过的源码构建，却比工作区里的源文件更晚。
pub fn predates_checkout(newest_file: Time, registered: Time) -> bool {
    newest_file < registered
}

/// 交给 git 删除之后的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ended {
    /// git 没有启动。
    NotStarted,
    /// git 自己退出。登记还在就说明它拒绝了，什么都没有删。
    Exited,
    /// git 被强制终止，可能已经删掉一部分。
    Killed,
}

/// 要不要删除本次命令建立的移除标记。登记已经消失时标记随之消失，删不删都一样。
pub fn drops_mark(ended: Ended) -> bool {
    match ended {
        Ended::NotStarted | Ended::Exited => true,
        Ended::Killed => false,
    }
}
