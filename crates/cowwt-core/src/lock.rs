//! 跨进程文件锁（Unix `flock` / Windows `LockFileEx`，由标准库封装）。

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// 限时等待时两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);

/// 持有期间锁有效，释放即解锁。
pub struct FileLock(#[allow(dead_code)] File);

fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

impl FileLock {
    pub fn exclusive(path: &Path) -> io::Result<Self> {
        let f = open(path)?;
        f.lock()?;
        Ok(Self(f))
    }

    pub fn shared(path: &Path) -> io::Result<Self> {
        let f = open(path)?;
        f.lock_shared()?;
        Ok(Self(f))
    }

    /// 最多等待 `limit`。超时、收到中断或无法建立锁文件时返回 `None`，
    /// 只用于“有锁更稳、没有也能继续”的场合。
    pub fn within(path: &Path, exclusive: bool, limit: Duration) -> Option<Self> {
        let f = open(path).ok()?;
        let deadline = Instant::now() + limit;
        loop {
            let attempt = if exclusive {
                f.try_lock()
            } else {
                f.try_lock_shared()
            };
            match attempt {
                Ok(()) => return Some(Self(f)),
                Err(TryLockError::WouldBlock)
                    if Instant::now() < deadline && !crate::interrupt::requested() =>
                {
                    std::thread::sleep(POLL);
                }
                Err(_) => return None,
            }
        }
    }
}

/// 某个已存在的锁文件此刻是否被别的进程独占。
pub fn is_held(path: &Path) -> bool {
    match File::open(path) {
        Ok(f) => matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)),
        Err(_) => false,
    }
}
