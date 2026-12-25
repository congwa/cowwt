//! 不覆盖的改名与原子交换。

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::Path;

/// 把 `from` 改名为 `to`；`to` 已存在时返回 `AlreadyExists`，绝不覆盖。
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match imp::exclusive(from, to) {
        Err(e) if unsupported(&e) => fallback(from, to),
        other => other,
    }
}

/// 把 `from` 移到打开着的目录 `dir` 里，名为 `name`；已存在时返回 `AlreadyExists`。
#[cfg(unix)]
pub fn rename_into(from: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let from_c = CString::new(from.as_os_str().as_bytes())?;
    let name = CString::new(name.as_bytes())?;
    let fd = dir.as_raw_fd();
    match imp::exclusive_at(&from_c, fd, &name) {
        Err(e) if unsupported(&e) => {}
        other => return other,
    }
    let check = |rc: libc::c_int| match rc {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    // SAFETY: 描述符有效，名字均以 NUL 结尾，stat 缓冲区由系统写入。
    unsafe {
        if !from.symlink_metadata()?.is_dir() {
            check(libc::linkat(
                libc::AT_FDCWD,
                from_c.as_ptr(),
                fd,
                name.as_ptr(),
                0,
            ))?;
            return std::fs::remove_file(from);
        }
        let mut st: libc::stat = std::mem::zeroed();
        let found = libc::fstatat(fd, name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW);
        if found == 0 {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        check(libc::renameat(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            fd,
            name.as_ptr(),
        ))
    }
}

/// 原子交换两个路径。任何一方不存在都会失败。
#[cfg(target_os = "macos")]
pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    imp::rename(a, b, libc::RENAME_SWAP)
}

fn unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    let by_code = matches!(
        e.raw_os_error(),
        Some(libc::ENOTSUP | libc::ENOSYS | libc::EINVAL)
    );
    #[cfg(not(unix))]
    let by_code = false;
    by_code || e.kind() == io::ErrorKind::Unsupported
}

/// 文件系统不支持不覆盖改名时：文件用硬链接占位，目录依靠改名不会覆盖非空目录的规则。
fn fallback(from: &Path, to: &Path) -> io::Result<()> {
    let meta = from.symlink_metadata()?;
    if !meta.is_dir() {
        std::fs::hard_link(from, to)?;
        return std::fs::remove_file(from);
    }
    if to.symlink_metadata().is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    pub fn rename(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: 两个指针都指向在调用期间有效的 NUL 结尾字符串。
        match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn exclusive(from: &Path, to: &Path) -> io::Result<()> {
        rename(from, to, libc::RENAME_EXCL)
    }

    pub fn exclusive_at(from: &CStr, dir: libc::c_int, name: &CStr) -> io::Result<()> {
        // SAFETY: 描述符有效，两个指针都指向 NUL 结尾字符串。
        let rc = unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                from.as_ptr(),
                dir,
                name.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        match rc {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    pub fn exclusive(from: &Path, to: &Path) -> io::Result<()> {
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        exclusive_at(&from, libc::AT_FDCWD, &to)
    }

    pub fn exclusive_at(from: &CStr, dir: libc::c_int, name: &CStr) -> io::Result<()> {
        const RENAME_NOREPLACE: libc::c_uint = 1;
        // SAFETY: 描述符有效，两个指针都指向在调用期间有效的 NUL 结尾字符串。
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                dir,
                name.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        match rc {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    pub fn exclusive(from: &Path, to: &Path) -> io::Result<()> {
        // 标准库会把长路径转成 `\\?\` 形式，这里直接调用系统接口，需要自己处理。
        let wide = |p: &Path| -> io::Result<Vec<u16>> {
            let p = std::path::absolute(p)?;
            let text = p.as_os_str();
            let verbatim = text.to_string_lossy().starts_with(r"\\");
            let prefix = if verbatim { "" } else { r"\\?\" };
            Ok(prefix
                .encode_utf16()
                .chain(text.encode_wide())
                .chain([0])
                .collect())
        };
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: 两个缓冲区都以 NUL 结尾，在调用期间有效。不带替换标志，目标存在时失败。
        match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use super::*;

    pub fn exclusive(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(unix)]
    pub fn exclusive_at(_: &std::ffi::CStr, _: i32, _: &std::ffi::CStr) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |n: &str| tmp.path().join(n);
        for run in [rename_new, fallback] {
            std::fs::write(at("a"), "a").unwrap();
            std::fs::write(at("b"), "b").unwrap();
            let kind = run(&at("a"), &at("b")).unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(at("b")).unwrap(), b"b");
            for d in ["d1", "d2"] {
                std::fs::create_dir(at(d)).unwrap();
                std::fs::write(at(d).join("x"), d).unwrap();
            }
            assert!(run(&at("d1"), &at("d2")).is_err());
            assert_eq!(std::fs::read(at("d2/x")).unwrap(), b"d2");
            run(&at("a"), &at("c")).unwrap();
            run(&at("d1"), &at("d3")).unwrap();
            assert!(!at("a").exists() && at("c").exists() && at("d3/x").exists());
            for d in ["d2", "d3"] {
                std::fs::remove_dir_all(at(d)).unwrap();
            }
            std::fs::remove_file(at("c")).unwrap();
        }
    }
}
