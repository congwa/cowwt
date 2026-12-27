//! Linux：`ioctl(FICLONE)`，适用于 Btrfs、开启 reflink 的 XFS、bcachefs 等。

use cowwt_git_shim::lang::pick;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub const MECHANISM: &str = "ioctl(FICLONE)";

pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        super::replica::copy_link(src, dst)?;
        return set_link_mtime(dst, meta.mtime(), meta.mtime_nsec());
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            pick(
                "只能克隆普通文件和符号链接",
                "only regular files and symbolic links can be cloned",
            ),
        ));
    }
    clone_handle(&File::open(src)?, dst)
}

pub fn clone_handle(from: &File, dst: &Path) -> io::Result<()> {
    let meta = from.metadata()?;
    let to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    let result = (|| {
        // SAFETY: 两个描述符在调用期间都保持打开。
        let rc = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE as _, from.as_raw_fd()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // 克隆会把 mtime 设成当前时间，必须写回，否则增量构建会误判过期。
        to.set_times(std::fs::FileTimes::new().set_modified(meta.modified()?))?;
        to.set_permissions(meta.permissions())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    result
}

fn set_link_mtime(path: &Path, sec: i64, nsec: i64) -> io::Result<()> {
    let p = CString::new(path.as_os_str().as_bytes())?;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT as _,
        },
        libc::timespec {
            tv_sec: sec as _,
            tv_nsec: nsec as _,
        },
    ];
    // SAFETY: 路径与时间数组在调用期间有效。
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            p.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn clone_dir(_src: &Path, _dst: &Path) -> Option<io::Result<()>> {
    None
}

/// 常见文件系统的魔数。
const MAGICS: &[(u64, &str)] = &[
    (0x9123_683E, "Btrfs"),
    (0x5846_5342, "XFS"),
    (0xCA45_1A4E, "bcachefs"),
    (0xEF53, "ext4"),
    (0x0102_1994, "tmpfs"),
    (0x794C_7630, "overlayfs"),
    (0x2FC1_2FC1, "ZFS"),
    (0xF2F5_2010, "F2FS"),
    (0x6969, "NFS"),
];

pub fn filesystem_name(path: &Path) -> Option<String> {
    let p = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs 是纯数据结构，零值合法；调用成功后字段由内核填充。
    let magic = unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(p.as_ptr(), &mut st) != 0 {
            return None;
        }
        st.f_type as u64 & 0xFFFF_FFFF
    };
    Some(
        MAGICS
            .iter()
            .find(|(m, _)| *m == magic)
            .map_or_else(|| format!("0x{magic:x}"), |(_, name)| (*name).to_owned()),
    )
}
