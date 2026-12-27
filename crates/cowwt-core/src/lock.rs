//! 跨进程文件锁（Unix `flock` / Windows `LockFileEx`，由标准库封装）。

use crate::fs::FileId;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// 限时等待时两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);

/// 持有期间锁有效，释放即解锁。
pub struct FileLock(File);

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

    /// 锁住的是不是 `path` 上此刻的那个文件。等待期间它可能已被删除并重新建立。
    pub fn is_at(&self, path: &Path) -> bool {
        match (FileId::of(&self.0), FileId::read(path)) {
            (Ok(mine), Ok(now)) => mine.same_object(&now),
            _ => false,
        }
    }

    /// 立即独占一个已经存在的文件；不存在或被占用时返回 `Ok(None)`。没有权限等其他情况
    /// 是错误：那里可能还有需要处理的内容，不能当作没有。
    pub fn existing(path: &Path) -> io::Result<Option<Self>> {
        let f = match OpenOptions::new().read(true).append(true).open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        match f.try_lock() {
            Ok(()) => Ok(Some(Self(f))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// 通过持锁的句柄读取内容。Windows 上别的句柄读不到被独占的文件。
    pub fn read_to_string(&self) -> io::Result<String> {
        use std::io::{Read, Seek};
        let mut f = &self.0;
        f.rewind()?;
        let mut text = String::new();
        f.read_to_string(&mut text)?;
        Ok(text)
    }

    /// 通过持锁的句柄把内容换成 `data`。
    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = &self.0;
        f.set_len(0)?;
        f.rewind()?;
        f.write_all(data)
    }

    /// 只试一次；被占用时返回 `Ok(None)`，无法建立锁文件时返回错误。
    pub fn attempt(path: &Path, exclusive: bool) -> io::Result<Option<Self>> {
        let f = open(path)?;
        let got = if exclusive {
            f.try_lock()
        } else {
            f.try_lock_shared()
        };
        match got {
            Ok(()) => Ok(Some(Self(f))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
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
