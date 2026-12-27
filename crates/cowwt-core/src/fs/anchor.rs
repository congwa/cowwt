//! 打开着的目录。之后的安装都相对这个目录对象，而不是它当时的路径：
//! 目录被移走时内容跟着它走，路径上换成别人的目录时也不会写错地方。

#[cfg(windows)]
use super::rename_new;
use super::FileId;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

pub struct Anchor {
    dir: File,
    /// 打开时的路径。
    path: PathBuf,
}

impl Anchor {
    /// 打开已经存在的目录，不跟随链接。
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            dir: imp::open(path)?,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 原来的路径上此刻是否仍是这个目录。
    pub fn in_place(&self) -> bool {
        match (FileId::of(&self.dir), FileId::read(&self.path)) {
            (Ok(mine), Ok(now)) => mine.same_object(&now),
            _ => false,
        }
    }

    /// 打开下一级目录；`create` 时不存在就建立。它是链接或文件时返回错误。
    pub fn child(&self, name: &OsStr, create: bool) -> io::Result<Self> {
        Ok(Self {
            dir: imp::child(self, name, create)?,
            path: self.path.join(name),
        })
    }

    /// 把 `from` 移入目录，名为 `name`。已存在时返回 `AlreadyExists`，绝不覆盖。
    pub fn receive(&self, from: &Path, name: &OsStr) -> io::Result<()> {
        imp::receive(self, from, name)
    }

    /// 目录里有没有名为 `name` 的东西；无法确定时按没有处理。
    pub fn contains(&self, name: &OsStr) -> bool {
        imp::contains(self, name)
    }

    /// 让子进程在这个目录里执行。
    #[cfg(unix)]
    pub fn enter(&self, cmd: &mut std::process::Command) -> io::Result<()> {
        use std::os::unix::process::CommandExt;
        let dir = self.dir.try_clone()?;
        // SAFETY: fork 之后只调用 fchdir，它是异步信号安全的；描述符由闭包持有。
        unsafe {
            cmd.pre_exec(
                move || match libc::fchdir(std::os::fd::AsRawFd::as_raw_fd(&dir)) {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                },
            );
        }
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use crate::fs::rename::rename_into;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    const FLAGS: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    pub fn open(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FLAGS)
            .open(path)
    }

    pub fn child(at: &Anchor, name: &OsStr, create: bool) -> io::Result<File> {
        let fd = at.dir.as_raw_fd();
        let name = CString::new(name.as_bytes())?;
        if create {
            // SAFETY: 描述符有效，名字以 NUL 结尾。
            let rc = unsafe { libc::mkdirat(fd, name.as_ptr(), 0o777) };
            if rc != 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
        }
        // SAFETY: 同上；成功时返回的描述符由 File 接管。
        match unsafe { libc::openat(fd, name.as_ptr(), libc::O_RDONLY | FLAGS) } {
            -1 => Err(io::Error::last_os_error()),
            fd => Ok(unsafe { File::from_raw_fd(fd) }),
        }
    }

    pub fn receive(at: &Anchor, from: &Path, name: &OsStr) -> io::Result<()> {
        rename_into(from, &at.dir, name)
    }

    pub fn contains(at: &Anchor, name: &OsStr) -> bool {
        let Ok(name) = CString::new(name.as_bytes()) else {
            return false;
        };
        // SAFETY: 描述符有效，名字以 NUL 结尾，stat 缓冲区由系统写入。
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            let flags = libc::AT_SYMLINK_NOFOLLOW;
            libc::fstatat(at.dir.as_raw_fd(), name.as_ptr(), &raw mut st, flags) == 0
        }
    }
}

/// 打开期间不允许别人移动或删除目录，因此路径始终指向它。
#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    pub fn open(path: &Path) -> io::Result<File> {
        let dir = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        // 目录联接与符号链接的类型都不是普通目录。
        if dir.metadata()?.file_type().is_dir() {
            Ok(dir)
        } else {
            Err(io::ErrorKind::NotADirectory.into())
        }
    }

    pub fn child(at: &Anchor, name: &OsStr, create: bool) -> io::Result<File> {
        let path = at.path.join(name);
        if create {
            match std::fs::create_dir(&path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
        open(&path)
    }

    pub fn receive(at: &Anchor, from: &Path, name: &OsStr) -> io::Result<()> {
        rename_new(from, &at.path.join(name))
    }

    pub fn contains(at: &Anchor, name: &OsStr) -> bool {
        at.path.join(name).symlink_metadata().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn follows_the_directory_instead_of_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |n: &str| tmp.path().join(n);
        for d in ["a", "a/sub", "stage"] {
            std::fs::create_dir(at(d)).unwrap();
        }
        for f in ["stage/x", "stage/y", "stage/z"] {
            std::fs::write(at(f), f).unwrap();
        }
        let anchor = Anchor::open(&at("a")).unwrap();
        assert!(anchor.in_place());
        std::fs::rename(at("a"), at("moved")).unwrap();
        std::fs::create_dir(at("a")).unwrap();
        assert!(!anchor.in_place());
        anchor.receive(&at("stage/x"), "x".as_ref()).unwrap();
        let sub = anchor.child("sub".as_ref(), false).unwrap();
        sub.receive(&at("stage/y"), "y".as_ref()).unwrap();
        assert!(at("moved/x").exists() && at("moved/sub/y").exists());
        assert_eq!(std::fs::read_dir(at("a")).unwrap().count(), 0);

        let taken = anchor.receive(&at("stage/z"), "x".as_ref());
        assert_eq!(taken.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        std::os::unix::fs::symlink(at("a"), at("moved/link")).unwrap();
        assert!(anchor.child("link".as_ref(), true).is_err());
        assert!(anchor.child("none".as_ref(), false).is_err());
        anchor.child("none".as_ref(), true).unwrap();
        assert!(at("moved/none").is_dir());
    }

    /// 打开期间系统不允许移动它，装入与读取照常。
    #[cfg(windows)]
    #[test]
    fn pins_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |n: &str| tmp.path().join(n);
        std::fs::create_dir(at("a")).unwrap();
        for f in ["x", "y"] {
            std::fs::write(at(f), f).unwrap();
        }
        let anchor = Anchor::open(&at("a")).unwrap();
        assert!(std::fs::rename(at("a"), at("b")).is_err());
        anchor.receive(&at("x"), "x".as_ref()).unwrap();
        assert!(anchor.receive(&at("y"), "x".as_ref()).is_err());
        assert_eq!(std::fs::read(at("a/x")).unwrap(), b"x");
        assert!(anchor.contains("x".as_ref()) && anchor.in_place());
        drop(anchor);
        std::fs::rename(at("a"), at("b")).unwrap();
    }
}
