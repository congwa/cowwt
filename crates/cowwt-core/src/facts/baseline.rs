//! 热基线的记录与位置。
//!
//! 热基线就是一份存下来的副本：`.git/cowwt/baseline/<代号>/` 里是干净的目录树与它的索引，
//! `baseline.json` 说明哪一代是当前的。它不登记为 git worktree，因此不会出现在
//! `git worktree list` 里。

use super::carried::Carried;
use crate::fs::unique_sibling;
use crate::git::Repo;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// 当前的格式。旧格式可能混有不同来源的缓存，一律视为不存在。
pub(crate) const FORMAT: u32 = 3;

/// `baseline.json` 的内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub(crate) format: u32,
    pub(crate) generation: String,
    pub commit: String,
    /// 创建时间，Unix 秒。
    pub created_at: u64,
    /// 携带的缓存。
    pub caches: Vec<Carried>,
}

impl Record {
    pub fn names(&self) -> Vec<String> {
        self.caches.iter().map(|c| c.path.clone()).collect()
    }
}

/// `baseline.json` 此刻的样子。
#[derive(Debug, Clone)]
pub(crate) enum Reading {
    Current(Record),
    /// 0.2.0 及更早的格式，或者内容损坏。
    Foreign,
    Missing,
    /// 文件在，却读不了：不知道哪一代是当前的，什么都不能清理。
    Unreadable,
}

pub(crate) fn read(repo: &Repo) -> Reading {
    let bytes = match std::fs::read(record_file(repo)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Reading::Missing,
        Err(_) => return Reading::Unreadable,
    };
    match serde_json::from_slice::<Record>(&bytes) {
        // 代号会拼进路径，只认得出是单独一级名字的才用。
        Ok(record) if record.format == FORMAT && is_name(&record.generation) => {
            Reading::Current(record)
        }
        _ => Reading::Foreign,
    }
}

fn is_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// 当前的热基线，仅用于展示。
pub fn current(repo: &Repo) -> Option<Record> {
    match read(repo) {
        Reading::Current(record) => {
            let at = Generation::named(repo, &record.generation);
            at.tree().is_dir().then_some(record)
        }
        _ => None,
    }
}

/// 当前热基线的目录树，仅用于统计占用。
pub fn tree(repo: &Repo) -> Option<PathBuf> {
    Some(Generation::named(repo, &current(repo)?.generation).tree())
}

/// 一代热基线在磁盘上的位置。只有观察、采集与提交可以使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    dir: PathBuf,
}

impl Generation {
    pub(crate) fn named(repo: &Repo, name: &str) -> Self {
        Self {
            dir: home(repo).join(name),
        }
    }

    /// 一个从来没有用过的代号。
    pub(crate) fn fresh(repo: &Repo) -> Self {
        Self {
            dir: unique_sibling(&home(repo).join("gen")),
        }
    }

    pub(crate) fn name(&self) -> String {
        let name = self.dir.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn tree(&self) -> PathBuf {
        self.dir.join("tree")
    }

    pub(crate) fn index(&self) -> PathBuf {
        self.dir.join("index")
    }

    /// 读取方与建立它的命令共享持有，清理方独占后才能删除这一代。
    pub(crate) fn pin(&self) -> PathBuf {
        let mut name = self.dir.clone().into_os_string();
        name.push(PIN);
        name.into()
    }

    /// 磁盘上的全部代，包括目录已删除、只剩 `.pin` 的。
    pub(crate) fn all(repo: &Repo) -> std::io::Result<Vec<Self>> {
        let entries = match std::fs::read_dir(home(repo)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let text = path.to_string_lossy();
            let dir = text.strip_suffix(PIN).map_or(path.clone(), PathBuf::from);
            let one = Self { dir };
            if !out.contains(&one) {
                out.push(one);
            }
        }
        Ok(out)
    }
}

const PIN: &str = ".pin";

fn home(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline")
}

pub(crate) fn record_file(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline.json")
}

/// 只在重建者之间互斥。沿用 0.2.0 的路径，升级期间新旧两版的重建仍然互斥。
pub(crate) fn rebuild_lock(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline.lock")
}
