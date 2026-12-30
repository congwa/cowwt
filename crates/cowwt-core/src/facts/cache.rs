//! 一项缓存处于什么状态。其他地方不再自行判断。

use super::carried::{Carried, Filled, Untouched};
use super::installed::{is_modules, marked_at, JITTER};
use super::locks::{LockFile, LockFiles};
use super::times;
use crate::config::Config;
use crate::git::index::HashKind;
use crate::lock::is_held;
use crate::pattern::{Match, Pattern};
use cowwt_decide::{State, Time};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 这些名字的目录里是工具随时改写的临时内容，少了它们只是重新生成。
pub(crate) const VOLATILE: [&str; 5] = [".cache", "cache", ".vite", ".vite-temp", ".tmp"];
/// 查找缓存时向下查看的目录层数，覆盖常见的 monorepo 布局。
pub(super) const SEARCH_DEPTH: usize = 2;
/// 最近这么久之内有过变化的，算正在变化。
const SETTLED: Time = 10_000_000_000;

/// 路径是否命中缓存白名单且未被排除。
pub fn wanted(rel: &str, cfg: &Config) -> bool {
    let hit = |list: &[Pattern]| list.iter().any(|p| p.matches(rel) == Match::Full);
    hit(&cfg.include) && !hit(&cfg.exclude)
}

/// 以 `/` 分隔的写法。
pub(crate) fn slashed(rel: &Path) -> String {
    let parts: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// 粗看：`root` 里有哪些缓存目录，不看它们里面。`avoid` 是其他工作区；`depth` 是向下
/// 查看的层数，`None` 表示不限。
pub(super) fn search(
    root: &Path,
    cfg: &Config,
    avoid: &[PathBuf],
    depth: Option<usize>,
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut level = vec![String::new()];
    let mut down = 0;
    while !level.is_empty() && depth.is_none_or(|limit| down <= limit) {
        let mut below = Vec::new();
        for dir in &level {
            let at = root.join(dir);
            // 每个工作区都要看，所以只读目录项，不读其中每个文件的属性。
            let entries = std::fs::read_dir(&at).into_iter().flatten().flatten();
            let entries = entries.map(|e| (e.file_name(), e.file_type().is_ok_and(|t| t.is_dir())));
            let (mut dirs, mut is_nested) = (Vec::new(), false);
            for (name, is_dir) in entries {
                is_nested |= down > 0 && name == ".git";
                if is_dir {
                    dirs.push(name);
                }
            }
            // 子模块或嵌套的仓库，里面的内容不归这里管。
            if is_nested {
                continue;
            }
            for entry in dirs {
                let name = entry.to_string_lossy();
                let rel = if dir.is_empty() {
                    name.clone().into_owned()
                } else {
                    format!("{dir}/{name}")
                };
                if wanted(&rel, cfg) {
                    found.insert(rel);
                } else if !name.starts_with('.') && !avoid.contains(&at.join(&entry)) {
                    below.push(rel);
                }
            }
        }
        level = below;
        down += 1;
    }
    found
}

/// 粗看一项：有没有，是不是空的。
pub(super) fn glance(at: &Path) -> State {
    // 链接不算：它指向的内容不在这个工作区里。
    if !at.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return State::Absent;
    }
    match std::fs::read_dir(at) {
        Err(_) => State::Absent,
        Ok(mut entries) => match entries.next() {
            None => State::Empty,
            Some(_) => State::Present,
        },
    }
}

/// 细看的结果。
#[derive(Debug, Clone)]
pub(crate) struct Detail {
    pub state: State,
    pub changed: Time,
    /// 带入之后又变化过，或者根本不是带入的。
    pub own: bool,
    /// 装它时依据的锁文件；不知道时为空。
    pub locks: Vec<LockFile>,
}

/// 细看工作区里的一项。
///
/// `skip` 接收相对缓存目录的路径，排除在外的不影响时间。
pub(super) fn examine(
    root: &Path,
    cache: &str,
    filled: &Filled,
    locks: &LockFiles,
    hash: HashKind,
    skip: &dyn Fn(&Path) -> bool,
) -> Detail {
    let at = root.join(cache);
    let state = glance(&at);
    let absent = |state| Detail {
        state,
        changed: cowwt_decide::EARLIEST,
        own: false,
        locks: Vec::new(),
    };
    if !state.is_carried() {
        return absent(state);
    }
    let placed = filled.placed(cache);
    match times::on_disk(&at, placed, since(root, cache, placed), skip) {
        Ok(changed) => describe(root, cache, changed, filled, locks, hash),
        Err(_) => absent(State::Absent),
    }
}

/// `node_modules` 带入或装完的时刻，较晚的那个。
pub(crate) fn since(root: &Path, cache: &str, placed: Option<Time>) -> Option<Time> {
    let marked = is_modules(cache).then(|| marked_at(root, cache)).flatten();
    marked.max(placed)
}

/// 已经知道目录最近变化的时间，得出其余各项。
pub(crate) fn describe(
    root: &Path,
    cache: &str,
    changed: Time,
    filled: &Filled,
    locks: &LockFiles,
    hash: HashKind,
) -> Detail {
    let current = || locks.current(root, cache, hash);
    let untouched = filled.untouched(cache, changed);
    let found = if is_modules(cache) {
        // 从没有带入过，或者带入之后又重新装过。
        let is_own = filled
            .placed(cache)
            .is_none_or(|placed| marked_at(root, cache).is_some_and(|at| at > placed));
        let install = is_own.then(|| locks.install(root, cache)).flatten();
        match (install, untouched) {
            (Some(install), _) if changed <= install.at.saturating_add(JITTER) => {
                // 读取期间锁文件可能刚好换过，所以读完再确认一次。
                let is_same = || locks.install(root, cache).is_some_and(|i| i.by_lock);
                let files = current().filter(|_| install.by_lock && is_same());
                Some((
                    changed.max(install.at),
                    true,
                    files.map_or_else(Vec::new, |(files, _)| files),
                ))
            }
            (None, Some(Untouched::Recorded(before))) if !is_own => {
                Some((before.changed, false, before.locks.clone()))
            }
            // 没有装完，装完或带入之后又被改动过，或者是 0.2.0 带入的，当时没有检查。
            _ => None,
        }
    } else if let Some(before) = untouched {
        Some((before.changed(), false, before.locks()))
    } else {
        // 没有标记可看：锁文件比缓存晚，就说不准是不是照着它装的。
        let files = current().filter(|(_, at)| *at <= changed);
        let files = files.map_or_else(Vec::new, |(files, _)| files);
        Some((changed, true, files))
    };
    let Some((changed, own, locks)) = found else {
        return Detail {
            state: State::Partial,
            changed,
            own: true,
            locks: Vec::new(),
        };
    };
    let is_changing = (own && is_recent(changed)) || is_building(&root.join(cache));
    Detail {
        state: if is_changing {
            State::Changing
        } else {
            State::Intact
        },
        changed,
        own,
        locks,
    }
}

impl Detail {
    pub fn carried(&self, cache: &str) -> Carried {
        Carried {
            path: cache.to_owned(),
            changed: self.changed,
            locks: self.locks.clone(),
        }
    }
}

fn is_recent(at: Time) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // 时间在未来的分不清是不是正在变化，只看相差多少。
    let now = i64::try_from(now.as_nanos()).unwrap_or(Time::MAX);
    now.abs_diff(at) < SETTLED.unsigned_abs()
}

/// cargo 构建期间会独占锁文件；此时复制 target 会得到写到一半的产物。
pub(crate) fn is_building(dir: &Path) -> bool {
    const LOCKS: [&str; 2] = [".cargo-lock", ".cargo-build-lock"];
    if !dir.join(".rustc_info.json").exists() {
        return false;
    }
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut locks = entries.flat_map(|e| LOCKS.map(|l| e.path().join(l)));
    locks.any(|lock| is_held(&lock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::set_mtime;
    use std::time::Duration;

    fn aged(at: &Path, secs: u64) {
        set_mtime(at, SystemTime::now() - Duration::from_secs(secs)).unwrap();
    }

    fn look(root: &Path, cache: &str) -> Detail {
        let locks = LockFiles::default();
        let filled = &Filled::Never;
        examine(root, cache, filled, &locks, HashKind::Sha1, &|_| false)
    }

    #[test]
    fn finds_caches_in_the_top_three_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in [
            "node_modules/x/node_modules",
            "a/node_modules",
            "a/b/target",
            "a/b/c/target",
            ".hidden/target",
            "sub/target",
            "other/target",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("sub/.git"), "gitdir: x").unwrap();
        let found = [Some(SEARCH_DEPTH), None]
            .map(|depth| search(root, &Config::default(), &[root.join("other")], depth))
            .map(|all| all.into_iter().collect::<Vec<_>>());
        let near = ["a/b/target", "a/node_modules", "node_modules"];
        assert_eq!(found[0], near);
        assert_eq!(
            found[1],
            [&["a/b/c/target", "a/b/target"][..], &near[1..]].concat()
        );
    }

    #[test]
    fn tells_the_states_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(look(root, "target").state, State::Absent);
        std::fs::write(root.join("target"), "").unwrap();
        assert_eq!(look(root, "target").state, State::Absent);
        std::fs::create_dir(root.join(".next")).unwrap();
        assert_eq!(look(root, ".next").state, State::Empty);
        std::fs::create_dir(root.join(".next/server")).unwrap();
        assert_eq!(look(root, ".next").state, State::Changing);
        aged(&root.join(".next/server"), 60);
        aged(&root.join(".next"), 60);
        let seen = look(root, ".next");
        assert_eq!((seen.state, seen.own), (State::Intact, true));
    }

    /// 没有标记可看的缓存只能比较时间：锁文件比它晚一点也不行。
    #[test]
    fn a_lock_file_replaced_after_installing_says_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".venv/lib")).unwrap();
        std::fs::write(root.join("uv.lock"), "1").unwrap();
        aged(&root.join(".venv/lib"), 60);
        aged(&root.join(".venv"), 60);
        aged(&root.join("uv.lock"), 61);
        assert_eq!(look(root, ".venv").locks.len(), 1);
        aged(&root.join("uv.lock"), 59);
        assert!(look(root, ".venv").locks.is_empty());
    }
}
