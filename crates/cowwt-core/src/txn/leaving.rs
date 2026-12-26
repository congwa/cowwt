//! 正在被移除的工作区的标记。
//!
//! `git worktree remove` 删除目录要花一阵子，这期间工作区仍然登记在册。别的命令若把它选作
//! 克隆来源，克隆到一半内容就没了。移除方在动手之前锁住一个标记文件，选源时避开带标记的
//! 工作区。锁在进程退出时由系统释放，被强制终止也不会让标记一直有效。

use crate::git::{Repo, Worktree};
use crate::lock::{is_held, FileLock};
use std::ffi::OsString;
use std::path::PathBuf;

fn dir(repo: &Repo) -> PathBuf {
    repo.state_dir().join("leaving")
}

/// 以工作区私有 git 目录的名字区分，它在仓库里是唯一的。
fn name(tree: &Worktree) -> Option<OsString> {
    let mut name = tree.git_dir()?.file_name()?.to_owned();
    name.push(".lock");
    Some(name)
}

/// 持有期间该工作区不会被选作来源。释放时一并删除标记文件。
pub struct Leaving {
    path: PathBuf,
    _lock: FileLock,
}

impl Drop for Leaving {
    fn drop(&mut self) {
        // 先删文件再放锁：放开之后别人可能已经锁上同名的新文件。
        let _ = std::fs::remove_file(&self.path);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// 标记 `tree` 即将被移除。仓库里还没有 cowwt 的状态、或标记建不了时返回 `None`：
/// 标记只是让别人少走弯路，没有它也不影响移除。
pub fn mark(repo: &Repo, tree: &Worktree) -> Option<Leaving> {
    if !repo.state_dir().is_dir() {
        return None;
    }
    let dir = dir(repo);
    let path = dir.join(name(tree)?);
    sweep(repo);
    // 目录和文件可能刚好被另一个结束的移除删掉，再试一次。
    for _ in 0..2 {
        std::fs::create_dir_all(&dir).ok()?;
        match FileLock::attempt(&path, true) {
            Ok(Some(lock)) if lock.is_at(&path) => return Some(Leaving { path, _lock: lock }),
            // 另一个进程正在移除同一个工作区，标记已经在了。
            Ok(None) => return None,
            _ => {}
        }
    }
    None
}

/// 删除被强制终止的移除留下的标记文件。
fn sweep(repo: &Repo) {
    for entry in std::fs::read_dir(dir(repo)).into_iter().flatten().flatten() {
        let path = entry.path();
        if let Ok(Some(lock)) = FileLock::existing(&path) {
            if lock.is_at(&path) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// 此刻带着标记的工作区。
pub struct Departing(Vec<OsString>);

impl Departing {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, tree: &Worktree) -> bool {
        !self.0.is_empty() && name(tree).is_some_and(|n| self.0.contains(&n))
    }
}

pub fn departing(repo: &Repo) -> Departing {
    let held = std::fs::read_dir(dir(repo))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_held(&e.path()))
        .map(|e| e.file_name())
        .collect();
    Departing(held)
}
