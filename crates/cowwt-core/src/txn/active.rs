//! 仓库级互斥：会改动工作区或 cowwt 状态的操作共享持有，卸载清理时独占。
//!
//! 事务进行期间，状态目录里可能是某个文件唯一的一份内容，此时不能清理。

use crate::git::Repo;
use crate::lock::{Attempt, FileLock, Patience, Share};
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 清理只需片刻，等得更久说明对方不正常。
const WAIT: Duration = Duration::from_secs(10);
/// 建立锁文件失败时，持续这么久才认定不是暂时的。
const SETTLE: Duration = Duration::from_millis(200);
/// 两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);

/// 放在状态目录之外：清理会删除整个状态目录。
fn lock_file(common_dir: &Path) -> PathBuf {
    common_dir.join("cowwt.lock")
}

/// 持有期间不会有人清理该仓库的状态。同一进程可以重复取得。
pub struct Active(#[allow(dead_code)] FileLock);

pub fn enter(repo: &Repo) -> Result<Active> {
    let path = lock_file(&repo.common_dir);
    let started = Instant::now();
    loop {
        match FileLock::lock(&path, Share::Shared, Patience::None) {
            // 等到锁时，文件可能已被刚完成的清理删除，此时要锁住新的那个。
            Attempt::Taken(lock) if lock.is_at(&path) => return Ok(Active(lock)),
            // Windows 上刚被删除的文件会短暂地拒绝访问。
            Attempt::Unopenable(e) if started.elapsed() > SETTLE => {
                return Err(e).with_context(|| {
                    pick(
                        "无法建立仓库锁文件",
                        "cannot create the lock file of the repository",
                    )
                })
            }
            Attempt::Taken(_) | Attempt::Busy | Attempt::Unopenable(_) => {}
        }
        crate::interrupt::check()?;
        ensure!(
            started.elapsed() < WAIT,
            pick(
                "该仓库的 cowwt 状态正在被清理",
                "the cowwt state of this repository is being cleaned up"
            )
        );
        std::thread::sleep(POLL);
    }
}

/// 没有任何操作在进行。释放时一并删除锁文件。
pub struct Alone {
    path: PathBuf,
    _lock: FileLock,
}

/// 有操作正在进行时立即返回错误。
pub fn alone(repo: &Repo) -> Result<Alone> {
    let path = lock_file(&repo.common_dir);
    match FileLock::lock(&path, Share::Exclusive, Patience::None) {
        Attempt::Taken(lock) if lock.is_at(&path) => Ok(Alone { path, _lock: lock }),
        Attempt::Taken(_) | Attempt::Busy => bail!(pick(
            "有 cowwt 操作正在该仓库中运行，没有清理",
            "a cowwt operation is running in this repository, so nothing was cleaned up",
        )),
        Attempt::Unopenable(e) => Err(e).with_context(|| {
            pick(
                "打不开仓库锁文件，没有清理",
                "cannot open the lock file of the repository, so nothing was cleaned up",
            )
        }),
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        // 仍持有锁时删除：正在等待的进程取得锁后会发现文件已经换了。
        let _ = std::fs::remove_file(&self.path);
    }
}
