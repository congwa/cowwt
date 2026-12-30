//! 依赖是照着哪一份锁文件装的。
//!
//! 时间只说明哪一项装得晚，不说明装的是什么：在较旧的提交上重新安装一次，旧依赖的时间
//! 反而最晚。所以有锁文件的缓存先比较锁文件，再比较时间。

use super::installed::{Install, Installs};
use crate::fs::FileId;
use crate::git::index::HashKind;
use cowwt_decide::Time;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const KINDS: [(&str, &[&str]); 3] = [
    (
        "node_modules",
        &[
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ],
    ),
    ("target", &["Cargo.lock"]),
    (
        ".venv",
        &[
            "uv.lock",
            "poetry.lock",
            "pdm.lock",
            "Pipfile.lock",
            "requirements.txt",
        ],
    ),
];

/// 一份锁文件：以 `/` 分隔的仓库相对路径，以及内容编号。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockFile {
    pub path: String,
    /// git 检出时可能转换换行，所以按原样与统一为 LF 各算一次；两者相同时只记一个。
    pub ids: Vec<String>,
}

pub(super) fn names(cache: &str) -> &'static [&'static str] {
    let name = cache.rsplit('/').next().unwrap_or(cache);
    KINDS
        .iter()
        .find(|(kind, _)| *kind == name)
        .map_or(&[], |(_, files)| files)
}

/// 缓存所在的目录及其各级上级目录，从近到远；根目录是空字符串。
pub(super) fn above(cache: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(cache);
    std::iter::from_fn(move || {
        let at = rest?;
        let up = at.rfind('/').map_or("", |i| &at[..i]);
        rest = (!at.is_empty() && !up.is_empty()).then_some(up);
        Some(up)
    })
}

pub(super) fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// 从缓存所在的目录向上，第一个有锁文件的目录里的全部锁文件。
fn nearest<T>(cache: &str, get: impl Fn(&str) -> Option<T>) -> Vec<(String, T)> {
    let files = names(cache);
    if files.is_empty() {
        return Vec::new();
    }
    above(cache)
        .map(|dir| {
            let paths = files.iter().map(|name| joined(dir, name));
            let found: Vec<(String, T)> = paths.filter_map(|p| get(&p).map(|t| (p, t))).collect();
            found
        })
        .find(|found| !found.is_empty())
        .unwrap_or_default()
}

/// 读不了时为 `None`。
type Ids = Arc<OnceLock<Option<Vec<String>>>>;

/// 工作区里的锁文件。许多缓存往往依据同一份，内容编号只在文件变过之后才重新计算。
#[derive(Debug, Default)]
pub(crate) struct LockFiles {
    known: Mutex<HashMap<PathBuf, (FileId, Ids)>>,
    installs: Installs,
}

impl LockFiles {
    /// 见 [`Installs::find`]。
    pub fn install(&self, root: &Path, cache: &str) -> Option<Arc<Install>> {
        self.installs.find(root, cache)
    }

    /// `cache` 当前依据的锁文件，以及其中最近的修改时间。没有锁文件时为 `None`。
    pub(super) fn current(
        &self,
        root: &Path,
        cache: &str,
        hash: HashKind,
    ) -> Option<(Vec<LockFile>, Time)> {
        let found = nearest(cache, |path| {
            let at = root.join(path);
            let id = FileId::read(&at).ok().filter(FileId::is_file)?;
            Some((self.ids(at, id, hash)?, id.mtime))
        });
        let latest = found.iter().map(|(_, (_, at))| *at).max()?;
        let files = found
            .into_iter()
            .map(|(path, (ids, _))| LockFile { path, ids });
        Some((files.collect(), latest))
    }

    fn ids(&self, at: PathBuf, id: FileId, hash: HashKind) -> Option<Vec<String>> {
        let slot = {
            let mut all = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            let (seen, slot) = all.entry(at.clone()).or_insert((id, Ids::default()));
            if *seen != id {
                (*seen, *slot) = (id, Ids::default());
            }
            slot.clone()
        };
        // 不在锁里读：不同的文件可以同时计算，同一份的等第一个算完。
        slot.get_or_init(|| Some(ids(&std::fs::read(&at).ok()?, hash)))
            .clone()
    }
}

fn ids(content: &[u8], hash: HashKind) -> Vec<String> {
    let id = |data: &[u8]| {
        let id = hash.object_id("blob", data);
        id.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let mut out = vec![id(content)];
    if content.windows(2).any(|pair| pair == b"\r\n") {
        let mut plain = Vec::with_capacity(content.len());
        for (i, &byte) in content.iter().enumerate() {
            if byte != b'\r' || content.get(i + 1) != Some(&b'\n') {
                plain.push(byte);
            }
        }
        out.push(id(&plain));
    }
    out
}

/// 目标提交里的锁文件：路径到内容编号。
#[derive(Debug, Default, Clone)]
pub(crate) struct Target {
    found: HashMap<String, String>,
    /// 已经查询过的路径。
    asked: BTreeSet<String>,
}

impl Target {
    /// 比较这些缓存还需要在目标提交里查询的路径。
    pub fn questions<'a>(&self, caches: impl Iterator<Item = &'a str>) -> Vec<String> {
        let mut out = BTreeSet::new();
        for cache in caches {
            for dir in above(cache) {
                out.extend(names(cache).iter().map(|name| joined(dir, name)));
            }
        }
        out.retain(|path| !self.asked.contains(path));
        out.into_iter().collect()
    }

    /// 记下对 `questions` 的回答。
    pub fn add(&mut self, questions: Vec<String>, found: HashMap<String, String>) {
        self.asked.extend(questions);
        self.found.extend(found);
    }

    /// 目标提交里有 `cache` 依据的锁文件；没有时无从比较。
    pub fn has(&self, cache: &str) -> bool {
        !nearest(cache, |path| self.found.get(path)).is_empty()
    }

    /// 装 `cache` 时依据的 `files` 与目标提交里的完全相同。没有锁文件的算不一致。
    pub fn agrees(&self, cache: &str, files: &[LockFile]) -> bool {
        let wanted = nearest(cache, |path| self.found.get(path));
        !wanted.is_empty()
            && wanted.len() == files.len()
            && wanted.iter().all(|(path, id)| {
                let same = |f: &LockFile| f.path == *path && f.ids.contains(id);
                files.iter().any(same)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let at = root.join(rel);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }

    fn target(files: &[(&str, &str)]) -> Target {
        let id = |text: &str| ids(text.as_bytes(), HashKind::Sha1).remove(0);
        let found = files.iter().map(|(p, t)| ((*p).to_owned(), id(t)));
        let mut out = Target::default();
        out.add(Vec::new(), found.collect());
        out
    }

    fn found(root: &Path, cache: &str) -> Vec<LockFile> {
        let all = LockFiles::default();
        let found = all.current(root, cache, HashKind::Sha1);
        found.map_or_else(Vec::new, |(files, _)| files)
    }

    #[test]
    fn a_shared_lock_file_is_read_once_until_it_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "package-lock.json", "1");
        let all = LockFiles::default();
        let look = |cache: &str| {
            let (files, _) = all.current(root, cache, HashKind::Sha1).unwrap();
            files
        };
        let slot = || {
            let all = all.known.lock().unwrap();
            assert_eq!(all.len(), 1);
            all.values().next().unwrap().1.clone()
        };
        let before = look("node_modules");
        let first = slot();
        for i in 0..10 {
            assert_eq!(look(&format!("packages/{i}/node_modules")), before);
        }
        assert!(Arc::ptr_eq(&first, &slot()));
        write(root, "package-lock.json", "22");
        assert_ne!(look("node_modules"), before);
        assert!(!Arc::ptr_eq(&first, &slot()));
    }

    #[test]
    fn knows_whether_the_target_has_lock_files() {
        let goal = target(&[("package-lock.json", "p")]);
        assert!(goal.has("node_modules") && goal.has("a/b/node_modules"));
        assert!(!goal.has("target") && !goal.has(".next"));
        assert!(!target(&[]).has("node_modules"));
    }

    #[test]
    fn the_nearest_directory_with_lock_files_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "package-lock.json", "root");
        write(root, "a/b/README", "");
        let cache = "a/b/node_modules";
        let files = found(root, cache);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "package-lock.json");
        assert!(target(&[("package-lock.json", "root")]).agrees(cache, &files));
        // 目标里更近的目录有了自己的锁文件。
        let nearer = target(&[("package-lock.json", "root"), ("a/yarn.lock", "x")]);
        assert!(!nearer.agrees(cache, &files));
        write(root, "a/yarn.lock", "x");
        let files = found(root, cache);
        assert_eq!(files[0].path, "a/yarn.lock");
        assert!(nearer.agrees(cache, &files));
    }

    #[test]
    fn every_lock_file_in_that_directory_must_agree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "package-lock.json", "p");
        write(root, "yarn.lock", "y");
        let files = found(root, "node_modules");
        assert_eq!(files.len(), 2);
        let both = [("package-lock.json", "p"), ("yarn.lock", "y")];
        assert!(target(&both).agrees("node_modules", &files));
        assert!(!target(&both[..1]).agrees("node_modules", &files));
        assert!(!target(&both).agrees("node_modules", &files[..1]));
        assert!(!target(&[both[0], ("yarn.lock", "z")]).agrees("node_modules", &files));
    }

    #[test]
    fn line_endings_converted_by_git_do_not_matter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "Cargo.lock", "a\r\nb\r\n");
        let files = found(root, "target");
        assert!(target(&[("Cargo.lock", "a\nb\n")]).agrees("target", &files));
        assert!(target(&[("Cargo.lock", "a\r\nb\r\n")]).agrees("target", &files));
        assert!(!target(&[("Cargo.lock", "a\nb")]).agrees("target", &files));
    }

    #[test]
    fn other_caches_have_no_lock_files() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "package-lock.json", "p");
        assert!(found(tmp.path(), ".next").is_empty());
        assert!(!target(&[("package-lock.json", "p")]).agrees(".next", &[]));
        assert!(!target(&[]).agrees("node_modules", &[]));
        assert!(found(tmp.path(), "target").is_empty());
    }

    #[test]
    fn asks_about_every_level_once() {
        let mut goal = Target::default();
        let caches = || ["a/b/target", "target", ".next"].into_iter();
        let all = goal.questions(caches());
        assert_eq!(all, ["Cargo.lock", "a/Cargo.lock", "a/b/Cargo.lock"]);
        goal.add(all, HashMap::new());
        assert!(goal.questions(caches()).is_empty());
        assert_eq!(goal.questions(["c/target"].into_iter()), ["c/Cargo.lock"]);
    }
}
