//! 热基线：存放在 `.git/cowwt/baseline/<代号>/` 的干净目录树，只保存预热好的依赖。
//!
//! 每次刷新都生成新的一代再原子切换，读者永远不会看到写到一半的基线。
//! 它不登记为 git worktree，因此不会出现在 `git worktree list` 里。

use super::repo::Repo;
use crate::fs::write_atomic;
use crate::lock::FileLock;
use crate::txn;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 当前的基线格式。旧格式没有核对过内容，还可能含有 `.env`，一律视为不存在。
pub const FORMAT: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Baseline {
    #[serde(default)]
    pub format: u32,
    pub generation: String,
    pub commit: String,
    /// 创建时间，Unix 秒。
    pub created_at: u64,
    /// 携带的缓存路径。
    pub caches: Vec<String>,
}

impl Baseline {
    pub fn current(repo: &Repo) -> Option<Self> {
        let bytes = std::fs::read(state_file(repo)).ok()?;
        let me: Self = serde_json::from_slice(&bytes).ok()?;
        (me.format == FORMAT && me.tree(repo).is_dir()).then_some(me)
    }

    pub fn dir(&self, repo: &Repo) -> PathBuf {
        generations(repo).join(&self.generation)
    }

    pub fn tree(&self, repo: &Repo) -> PathBuf {
        self.dir(repo).join("tree")
    }

    pub fn index(&self, repo: &Repo) -> PathBuf {
        self.dir(repo).join("index")
    }

    /// 切换为当前基线，并清理不再被引用的旧代。调用方须持有独占锁。
    pub fn activate(&self, repo: &Repo, in_use: &[PathBuf]) -> Result<()> {
        write_atomic(&state_file(repo), &serde_json::to_vec_pretty(self)?)?;
        prune_generations(repo, Some(&self.generation), in_use);
        Ok(())
    }
}

/// 删除除 `keep` 与仍被叠加挂载引用的以外的所有基线代。
pub fn prune_generations(repo: &Repo, keep: Option<&str>, in_use: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(generations(repo)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let kept = keep.is_some_and(|k| entry.file_name() == k)
            || in_use.iter().any(|p| p.starts_with(&path));
        if !kept {
            let _ = txn::discard_state(repo, &path);
        }
    }
}

pub fn generations(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline")
}

pub fn state_file(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline.json")
}

fn lock_file(repo: &Repo) -> PathBuf {
    repo.state_dir().join("baseline.lock")
}

/// 读取基线的命令克隆完就放开，移除工作区时最多为它们等这么久。
const READERS: Duration = Duration::from_secs(3);
/// 等读取方期间两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);
/// 移除工作区时的移交按普通优先级进行，几秒就结束；新建工作区最多为它等这么久。
const HAND_OVER: Duration = Duration::from_secs(10);
/// 等移交期间两次尝试的间隔。
const HAND_OVER_POLL: Duration = Duration::from_millis(20);

/// 作为克隆源读取基线期间持有，防止它被并发的重建清理掉。
/// 正在重建时返回 `None`：`baseline refresh` 以后台优先级运行，不值得为它等待。
pub fn read_lock(repo: &Repo) -> Option<FileLock> {
    FileLock::within(&lock_file(repo), false, Duration::ZERO)
}

/// 同 [`read_lock`]，但在 `handing_over` 为真期间等重建结束，有上限。
/// 占着基线的若不是移交而是 `baseline refresh`，那次移除一结束就不再等。
pub fn read_lock_during(repo: &Repo, handing_over: impl Fn() -> bool) -> Option<FileLock> {
    let deadline = Instant::now() + HAND_OVER;
    loop {
        if let Some(lock) = read_lock(repo) {
            return Some(lock);
        }
        if Instant::now() >= deadline || crate::interrupt::requested() || !handing_over() {
            // 移交可能恰好在两次查看之间结束。
            return read_lock(repo);
        }
        std::thread::sleep(HAND_OVER_POLL);
    }
}

pub fn write_lock(repo: &Repo) -> std::io::Result<FileLock> {
    FileLock::exclusive(&lock_file(repo))
}

/// 不为别的重建排队：有命令正在重建基线时返回 `Ok(None)`。占用方都只是在读取时等它们
/// 读完，过了上限仍返回 `Ok(None)`。同时给出有没有等过。
pub fn write_lock_after_readers(repo: &Repo) -> std::io::Result<Option<(FileLock, bool)>> {
    let path = lock_file(repo);
    let deadline = Instant::now() + READERS;
    let mut waited = false;
    loop {
        if let Some(lock) = FileLock::attempt(&path, true)? {
            return Ok(Some((lock, waited)));
        }
        // 拿得到共享锁，说明没有人在重建。试完立刻放开，否则自己就挡住了上面的独占锁。
        // 每一轮都要看：一起等读取方的另一个命令可能已经抢先开始重建。
        let rebuilding = FileLock::attempt(&path, false)?.is_none();
        if rebuilding || Instant::now() >= deadline || crate::interrupt::requested() {
            return Ok(None);
        }
        waited = true;
        std::thread::sleep(POLL);
    }
}
