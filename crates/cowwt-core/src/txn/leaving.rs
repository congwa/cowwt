//! 正在被移除的工作区的标记，以及正把某个工作区当作克隆来源的命令留下的记号。
//!
//! `git worktree remove` 删除目录要花一阵子，这期间工作区仍然登记在册。别的命令若把它选作
//! 克隆来源，克隆到一半内容就没了。每个工作区对应两个文件：
//!
//! - `<名>.lock`：移除方动手之前独占，之后开始的命令看到它就避开这个工作区；
//! - `<名>.reading`：读取方克隆期间共享，移除方等它们放开再让 git 删除，有上限。
//!
//! 移除方先建立标记、再看有没有人在读；读取方先留下记号、再看标记。两边总有一方看得到对方。
//!
//! 标记以文件存在为准，移除结束时删除。移除方被强制终止时文件会留下来：那个工作区可能
//! 已经删到一半，只要它还登记在册就一直不作为来源，直到再次移除它。记号以锁为准，
//! 进程退出时由系统释放。

use crate::git::{Repo, Worktree};
use crate::lock::FileLock;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 读取方克隆完就放开，移除工作区时最多为它们等这么久。
const READERS: Duration = Duration::from_secs(3);
/// 等读取方期间两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);
/// 记号文件刚好被别人清理掉时，重新留下记号的次数。
const RETRIES: usize = 5;

fn dir(repo: &Repo) -> PathBuf {
    repo.state_dir().join("leaving")
}

/// 以工作区私有 git 目录的名字区分，它在仓库里是唯一的。主工作区不会被移除，没有对应的文件。
fn file(repo: &Repo, tree: &Worktree, kind: &str) -> Option<PathBuf> {
    let git_dir = tree.git_dir()?;
    if git_dir.parent()?.file_name()? != "worktrees" {
        return None;
    }
    let mut name = git_dir.file_name()?.to_owned();
    name.push(kind);
    Some(dir(repo).join(name))
}

/// 持有期间该工作区不会被选作来源。释放时一并删除标记文件。
pub struct Leaving {
    path: PathBuf,
    _lock: FileLock,
    /// 读取方都已放开时，独占着它们的记号文件。
    readers: Option<(PathBuf, FileLock)>,
}

impl Drop for Leaving {
    fn drop(&mut self) {
        // 先删文件再放锁：放开之后别人可能已经锁上同名的新文件。
        if let Some((path, _lock)) = &self.readers {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_file(&self.path);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// 标记 `tree` 即将被移除，并等正在读它的命令读完。仓库里还没有 cowwt 的状态、或标记
/// 建不了时返回 `None`：标记只是让别人少走弯路，没有它也不影响移除。
pub fn mark(repo: &Repo, tree: &Worktree) -> Option<Leaving> {
    if !repo.state_dir().is_dir() {
        return None;
    }
    let path = file(repo, tree, ".lock")?;
    let reading = file(repo, tree, ".reading")?;
    // 目录和文件可能刚好被另一个结束的移除删掉，再试一次。
    for _ in 0..2 {
        match FileLock::attempt(&path, true) {
            Ok(Some(lock)) if lock.is_at(&path) => {
                let readers = after_readers(&reading).map(|lock| (reading, lock));
                return Some(Leaving {
                    path,
                    _lock: lock,
                    readers,
                });
            }
            // 另一个进程正在移除同一个工作区，标记已经在了。
            Ok(None) => return None,
            _ => {}
        }
    }
    None
}

/// 等读取方都放开后独占它们的记号文件；过了上限返回 `None`，移除照常进行。
fn after_readers(reading: &Path) -> Option<FileLock> {
    let deadline = Instant::now() + READERS;
    loop {
        match FileLock::attempt(reading, true) {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) if Instant::now() < deadline && !crate::interrupt::requested() => {
                std::thread::sleep(POLL);
            }
            _ => return None,
        }
    }
}

/// 没有别人锁着时删除 `path`。
fn discard_unused(path: &Path) {
    if let Ok(Some(lock)) = FileLock::existing(path) {
        // 先删文件再放锁，理由同上。
        if lock.is_at(path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 删除被强制终止的命令留下的文件。工作区还登记在册的标记留着：它的移除没有做完。
/// 工作区已经不在的要及时删掉，否则以后同名的新工作区会被当成正在移除。
pub fn sweep(repo: &Repo) {
    let registered = repo.common_dir.join("worktrees");
    for entry in std::fs::read_dir(dir(repo)).into_iter().flatten().flatten() {
        let path = entry.path();
        let unfinished = path.extension().is_some_and(|e| e == "lock")
            && path
                .file_stem()
                .is_some_and(|n| registered.join(n).exists());
        if !unfinished {
            discard_unused(&path);
        }
    }
}

/// 把某个工作区当作克隆来源读取期间持有，移除方会等它放开。
pub struct Reading(Option<(PathBuf, FileLock)>);

impl Drop for Reading {
    fn drop(&mut self) {
        if let Some((path, lock)) = self.0.take() {
            drop(lock);
            // 没有别人在读了就不把文件留在状态目录里。
            discard_unused(&path);
            if let Some(dir) = path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

/// 开始读取 `tree`。它正在被移除、或移除到一半被终止时返回 `None`，不能再作为来源。
/// 记号留不下来时照常读取：少了它只是移除方不会等，与没有这层保护时一样。
pub fn read(repo: &Repo, tree: &Worktree) -> Option<Reading> {
    let unguarded = Some(Reading(None));
    let (Some(mark), Some(path)) = (file(repo, tree, ".lock"), file(repo, tree, ".reading")) else {
        return unguarded;
    };
    let marked = || mark.symlink_metadata().is_ok();
    if marked() {
        return None;
    }
    if !repo.state_dir().is_dir() {
        return unguarded;
    }
    for _ in 0..RETRIES {
        match FileLock::attempt(&path, false) {
            Ok(Some(lock)) if lock.is_at(&path) => {
                let reading = Reading(Some((path, lock)));
                // 标记可能是在留下记号之前的一瞬间加上的。
                return (!marked()).then_some(reading);
            }
            // 文件在打开与加锁之间被清理掉了，换成新的再来。
            Ok(Some(_)) => {}
            Ok(None) if marked() => return None,
            // 别的命令正在清理这个文件，转眼就好。
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(_) => break,
        }
    }
    unguarded
}
