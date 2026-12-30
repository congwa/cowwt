//! 带入缓存时记下的内容：每一项最近变化的时间，以及所依据的锁文件。
//!
//! 克隆出来的目录，修改时间都是克隆的那一刻，直接比较会让刚从旧热基线新建的工作区显得
//! 最新。所以来源里的时间随缓存一起传下去：工作区记在登记目录的 `cowwt-filled` 里，
//! 热基线记在 `baseline.json` 里。

use super::locks::LockFile;
use crate::evidence::filesystem_clock;
use crate::fs::{write_atomic, FileId};
use anyhow::Result;
use cowwt_decide::{Time, EARLIEST};
use serde::{Deserialize, Serialize};
use std::path::Path;

const FILLED: &str = "cowwt-filled";

/// 一项缓存在来源里的情况。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Carried {
    /// 以 `/` 分隔的仓库相对路径。
    pub path: String,
    /// 最近变化的时间，纳秒。
    pub changed: Time,
    #[serde(default)]
    pub locks: Vec<LockFile>,
}

/// 登记目录里的 `cowwt-filled`。
#[derive(Debug, Clone, Default)]
pub(crate) enum Filled {
    /// 没有经过 cowwt 带入缓存。
    #[default]
    Never,
    /// 0.2.0 留下的，只知道什么时候带入。
    Legacy(Time),
    Known(File),
}

/// `cowwt-filled` 的内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct File {
    caches: Vec<Placed>,
    /// 更早由 0.2.0 带入过缓存的时刻。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy: Option<Time>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Placed {
    /// 装入完成的时刻。此后又有变化的，才是这个工作区自己的变化。
    placed: Time,
    #[serde(flatten)]
    from: Carried,
}

/// 带入之后没有变化的缓存，在来源里的情况。
pub(super) enum Untouched<'a> {
    Recorded(&'a Carried),
    /// 没有记下来，视为最早。
    Unrecorded,
}

impl Filled {
    pub fn read(git_dir: &Path) -> Self {
        let file = git_dir.join(FILLED);
        let Ok(bytes) = std::fs::read(&file) else {
            return Self::Never;
        };
        match serde_json::from_slice::<File>(&bytes) {
            Ok(file) => Self::Known(file),
            Err(_) => FileId::read(&file).map_or(Self::Never, |id| Self::Legacy(id.mtime)),
        }
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        let known: &[Placed] = match self {
            Self::Known(file) => &file.caches,
            _ => &[],
        };
        known.iter().map(|p| p.from.path.as_str())
    }

    /// `cache` 带入这个工作区的时刻；不是带入的为 `None`。
    pub fn placed(&self, cache: &str) -> Option<Time> {
        match self {
            Self::Never => None,
            Self::Legacy(at) => Some(*at),
            Self::Known(file) => {
                let one = file.caches.iter().find(|p| p.from.path == cache);
                one.map(|p| p.placed).or(file.legacy)
            }
        }
    }

    /// `cache` 最近一次变化在 `newest`，它是不是带入时的样子。
    pub(super) fn untouched(&self, cache: &str, newest: Time) -> Option<Untouched<'_>> {
        match self {
            Self::Never => None,
            Self::Legacy(at) => (newest <= *at).then_some(Untouched::Unrecorded),
            Self::Known(file) => match file.caches.iter().find(|p| p.from.path == cache) {
                Some(one) => (newest <= one.placed).then_some(Untouched::Recorded(&one.from)),
                None => (newest <= file.legacy?).then_some(Untouched::Unrecorded),
            },
        }
    }
}

/// 缓存已经装入，记下它们在来源里的情况。先前带入、这一次没有动的照旧保留。
pub(crate) fn mark_filled(git_dir: &Path, brought: Vec<Carried>) -> Result<()> {
    let now = filesystem_clock(git_dir)?;
    let mut file = match Filled::read(git_dir) {
        Filled::Known(file) => file,
        Filled::Never => File::default(),
        Filled::Legacy(at) => File {
            legacy: Some(at),
            ..File::default()
        },
    };
    let mut caches = file.caches;
    caches.retain(|old| brought.iter().all(|new| new.path != old.from.path));
    caches.extend(brought.into_iter().map(|from| Placed { placed: now, from }));
    file.caches = caches;
    let text = serde_json::to_vec_pretty(&file)?;
    write_atomic(&git_dir.join(FILLED), &text)?;
    Ok(())
}

impl Untouched<'_> {
    pub(super) fn changed(&self) -> Time {
        match self {
            Self::Recorded(from) => from.changed,
            Self::Unrecorded => EARLIEST,
        }
    }

    pub(super) fn locks(&self) -> Vec<LockFile> {
        match self {
            Self::Recorded(from) => from.locks.clone(),
            Self::Unrecorded => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carried(path: &str, changed: Time) -> Carried {
        Carried {
            path: path.into(),
            changed,
            locks: Vec::new(),
        }
    }

    #[test]
    fn remembers_where_each_cache_came_from() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(Filled::read(dir.path()), Filled::Never));
        mark_filled(dir.path(), vec![carried("a", 5), carried("b", 6)]).unwrap();
        mark_filled(dir.path(), vec![carried("b", 9)]).unwrap();
        let filled = Filled::read(dir.path());
        assert_eq!(filled.paths().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(filled.untouched("a", 0).unwrap().changed(), 5);
        assert_eq!(filled.untouched("b", 0).unwrap().changed(), 9);
        assert!(filled.untouched("a", Time::MAX).is_none());
        assert!(filled.untouched("c", 0).is_none());
    }

    #[test]
    fn what_the_old_version_brought_is_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILLED), "").unwrap();
        let filled = Filled::read(dir.path());
        assert_eq!(filled.untouched("a", 0).unwrap().changed(), EARLIEST);
        assert!(filled.untouched("a", Time::MAX).is_none());
        // 之后又由新版带入了别的缓存。
        mark_filled(dir.path(), vec![carried("b", 9)]).unwrap();
        let filled = Filled::read(dir.path());
        assert_eq!(filled.untouched("a", 0).unwrap().changed(), EARLIEST);
        assert_eq!(filled.untouched("b", 0).unwrap().changed(), 9);
    }
}
