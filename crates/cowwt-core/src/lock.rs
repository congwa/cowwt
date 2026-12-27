//! 跨进程文件锁（Unix `flock` / Windows `LockFileEx`，由标准库封装）。
//!
//! 加锁有三种结果，调用方必须分别处理：“被占用”说明有人在做同一件事，“打不开”说明这里
//! 无从协调，两者该做的事不同。

use crate::fs::FileId;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// 等待时两次尝试的间隔。
const POLL: Duration = Duration::from_millis(5);

/// 持有期间锁有效，释放即解锁。
#[derive(Debug)]
pub struct FileLock(File);

/// 加锁的结果。
#[must_use]
#[derive(Debug)]
pub enum Attempt {
    Taken(FileLock),
    /// 别的进程持有着；限时等待时也包括超时与收到中断。
    Busy,
    /// 没有权限、文件系统只读、不支持加锁等。
    Unopenable(io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Share {
    Exclusive,
    Shared,
}

/// 等多久。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patience {
    /// 只试一次。
    None,
    UpTo(Duration),
    /// 直到轮到自己，或收到中断。
    Forever,
}

fn create(path: &Path) -> io::Result<File> {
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

fn acquire(file: File, share: Share, patience: Patience) -> Attempt {
    let started = Instant::now();
    loop {
        let got = match share {
            Share::Exclusive => file.try_lock(),
            Share::Shared => file.try_lock_shared(),
        };
        match got {
            Ok(()) => return Attempt::Taken(FileLock(file)),
            Err(TryLockError::Error(e)) => return Attempt::Unopenable(e),
            Err(TryLockError::WouldBlock) => {}
        }
        let is_over = match patience {
            Patience::None => true,
            Patience::UpTo(limit) => started.elapsed() >= limit,
            Patience::Forever => false,
        };
        if is_over || crate::interrupt::requested() {
            return Attempt::Busy;
        }
        std::thread::sleep(POLL);
    }
}

impl FileLock {
    /// 锁住 `path`，文件不存在时建立。
    pub fn lock(path: &Path, share: Share, patience: Patience) -> Attempt {
        match create(path) {
            Ok(file) => acquire(file, share, patience),
            Err(e) => Attempt::Unopenable(e),
        }
    }

    /// 独占 `path`，一直等到轮到自己。收到中断时返回错误。
    pub fn wait(path: &Path) -> io::Result<Self> {
        match Self::lock(path, Share::Exclusive, Patience::Forever) {
            Attempt::Taken(lock) => Ok(lock),
            Attempt::Busy => Err(io::ErrorKind::Interrupted.into()),
            Attempt::Unopenable(e) => Err(e),
        }
    }

    /// 立即锁住一个已经存在的文件，不存在时返回 `None`。
    pub fn existing(path: &Path, share: Share) -> Option<Attempt> {
        let mut options = OpenOptions::new();
        // 共享只需要读，只读的文件系统上也能取得。
        options.read(true).append(share == Share::Exclusive);
        match options.open(path) {
            Ok(file) => Some(acquire(file, share, Patience::None)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => Some(Attempt::Unopenable(e)),
        }
    }

    /// 锁住的是不是 `path` 上此刻的那个文件。等待期间它可能已被删除并重新建立。
    pub fn is_at(&self, path: &Path) -> bool {
        match (FileId::of(&self.0), FileId::read(path)) {
            (Ok(mine), Ok(now)) => mine.same_object(&now),
            _ => false,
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
}

/// 某个已存在的锁文件此刻是否被别的进程独占。看不了的按没有处理。
pub fn is_held(path: &Path) -> bool {
    matches!(FileLock::existing(path, Share::Shared), Some(Attempt::Busy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_taken_from_busy_from_unopenable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/x.lock");
        assert!(FileLock::existing(&path, Share::Shared).is_none());
        let try_lock = |share| FileLock::lock(&path, share, Patience::None);

        let Attempt::Taken(first) = try_lock(Share::Shared) else {
            panic!("free");
        };
        assert!(first.is_at(&path));
        assert!(matches!(try_lock(Share::Shared), Attempt::Taken(_)));
        assert!(matches!(try_lock(Share::Exclusive), Attempt::Busy));
        assert!(!is_held(&path));
        drop(first);

        // 别的测试此刻正在启动进程时，子进程换成新程序之前还带着这个文件。
        let soon = Patience::UpTo(Duration::from_secs(10));
        let Attempt::Taken(alone) = FileLock::lock(&path, Share::Exclusive, soon) else {
            panic!("free again");
        };
        assert!(matches!(try_lock(Share::Shared), Attempt::Busy));
        assert!(is_held(&path));
        let limit = Patience::UpTo(Duration::from_millis(20));
        let waited = FileLock::lock(&path, Share::Shared, limit);
        assert!(matches!(waited, Attempt::Busy));
        drop(alone);

        // 上级“目录”其实是文件，无从建立锁。
        let inside = path.join("y.lock");
        let blocked = FileLock::lock(&inside, Share::Exclusive, Patience::None);
        assert!(matches!(blocked, Attempt::Unopenable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_permission_is_not_someone_else_holding_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
        if File::open(&path).is_ok() {
            return; // root 不受权限限制。
        }
        for share in [Share::Shared, Share::Exclusive] {
            let got = FileLock::lock(&path, share, Patience::None);
            assert!(matches!(got, Attempt::Unopenable(_)));
            let got = FileLock::existing(&path, share);
            assert!(matches!(got, Some(Attempt::Unopenable(_))));
        }
        assert!(!is_held(&path));
    }

    #[test]
    fn a_replaced_file_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, moved) = (dir.path().join("x.lock"), dir.path().join("old"));
        let Attempt::Taken(lock) = FileLock::lock(&path, Share::Shared, Patience::None) else {
            panic!("free");
        };
        #[allow(clippy::disallowed_methods)]
        if std::fs::rename(&path, &moved).is_err() {
            return; // Windows 不允许改名打开着的文件。
        }
        assert!(!lock.is_at(&path));
        std::fs::write(&path, "").unwrap();
        assert!(!lock.is_at(&path));
    }
}
