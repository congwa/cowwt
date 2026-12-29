//! 文件身份：判断“还是不是同一个文件、有没有被动过”的唯一依据。

use super::Kind;
use serde::{Deserialize, Serialize};
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// 任何通过写入、截断、改名、改权限进行的修改，都会改变其中至少一个字段。
///
/// 例外是内存映射写入：系统不保证及时更新时间戳，git 同样察觉不到。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileId {
    pub kind: Kind,
    pub dev: u64,
    /// Windows 的文件编号有 128 位，拆成高低两半便于保存。
    pub ino: (u64, u64),
    /// 目录恒为 0：它的大小没有跨平台的含义。
    pub size: u64,
    /// 时间都是自 Unix 纪元起的纳秒数。
    pub mtime: i64,
    /// 元数据变更时间。Windows 取 `ChangeTime`，而不是同名的创建时间。
    pub ctime: i64,
    /// 创建时间；平台不提供时为 0。
    pub created: i64,
    /// 权限位，不含文件类型，也不含 setuid 与 setgid：以 nosuid 挂载的卷上，
    /// 批量查询看不到这两位，单独查询却看得到。改动它们仍会更新 `ctime`。
    pub mode: u32,
    /// 非普通文件恒为 1。
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
}

pub(super) const PERMISSION_BITS: u32 = 0o1777;

impl FileId {
    /// 不跟随链接。
    pub fn read(path: &Path) -> io::Result<Self> {
        imp::read(path)
    }

    pub fn of(file: &File) -> io::Result<Self> {
        imp::of(file)
    }

    /// `path` 的创建时间，`self` 是刚读到的它。Linux 上要另外查询，所以没有放进 `created`。
    /// 查不到时为 `None`。
    pub fn born(&self, path: &Path) -> Option<i64> {
        if self.created != 0 {
            return Some(self.created);
        }
        #[cfg(target_os = "linux")]
        return born(path);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            None
        }
    }

    /// 把全部字段计入摘要。
    pub fn hash_into(&self, h: &mut xxhash_rust::xxh3::Xxh3) {
        let kind = match self.kind {
            Kind::File { .. } => 0u32,
            Kind::Symlink => 1,
            Kind::Dir => 2,
            Kind::Other => 3,
        };
        for v in [self.dev, self.ino.0, self.ino.1, self.size] {
            h.update(&v.to_le_bytes());
        }
        for v in [self.mtime, self.ctime, self.created] {
            h.update(&v.to_le_bytes());
        }
        for v in [kind, self.mode, self.nlink, self.uid, self.gid, self.flags] {
            h.update(&v.to_le_bytes());
        }
    }

    pub fn is_file(&self) -> bool {
        matches!(self.kind, Kind::File { .. })
    }

    /// 是否为磁盘上的同一个对象，不论内容是否变过。
    pub fn same_object(&self, other: &Self) -> bool {
        (self.dev, self.ino) == (other.dev, other.ino)
    }

    /// 除 `ctime` 外全部相同。改名会更新 `ctime`，因此只用于刚经历改名的文件，
    /// 并且必须另外比对内容。
    pub fn same_except_ctime(&self, other: &Self) -> bool {
        Self {
            ctime: other.ctime,
            ..*self
        } == *other
    }
}

/// 直接调用 `statx`：标准库不是在每个目标上都提供创建时间。
#[cfg(target_os = "linux")]
fn born(path: &Path) -> Option<i64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: 全零是这个纯数据结构的有效取值。
    let mut found: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: `path` 以零结尾，`found` 在调用期间有效，大小与内核约定的相同。
    let failed = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BTIME,
            &raw mut found,
        )
    };
    // 文件系统不记录时，返回的 `stx_mask` 里没有这一位。
    let is_known = failed == 0 && found.stx_mask & libc::STATX_BTIME != 0;
    let at = found.stx_btime;
    is_known.then(|| at.tv_sec * 1_000_000_000 + i64::from(at.tv_nsec))
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const NANOS: i64 = 1_000_000_000;

    pub fn read(path: &Path) -> io::Result<FileId> {
        Ok(from(&path.symlink_metadata()?))
    }

    pub fn of(file: &File) -> io::Result<FileId> {
        Ok(from(&file.metadata()?))
    }

    fn from(m: &Metadata) -> FileId {
        let ft = m.file_type();
        let mode = m.mode() & PERMISSION_BITS;
        let kind = if ft.is_file() {
            Kind::File {
                executable: mode & 0o100 != 0,
            }
        } else if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_dir() {
            Kind::Dir
        } else {
            Kind::Other
        };
        #[cfg(target_os = "macos")]
        let (created, flags) = {
            use std::os::macos::fs::MetadataExt as Mac;
            (
                m.st_birthtime() * NANOS + m.st_birthtime_nsec(),
                Mac::st_flags(m),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let (created, flags) = (0, 0);
        FileId {
            kind,
            dev: m.dev(),
            ino: (m.ino(), 0),
            size: if ft.is_dir() { 0 } else { m.size() },
            mtime: m.mtime() * NANOS + m.mtime_nsec(),
            ctime: m.ctime() * NANOS + m.ctime_nsec(),
            created,
            mode,
            nlink: if ft.is_file() { m.nlink() as u32 } else { 1 },
            uid: m.uid(),
            gid: m.gid(),
            flags,
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO,
    };

    const TICK_NANOS: i64 = 100;
    /// 1601 年到 1970 年之间的 100 纳秒数。
    const EPOCH_DIFF_TICKS: i64 = 116_444_736_000_000_000;

    pub fn read(path: &Path) -> io::Result<FileId> {
        // 只查询属性，不与任何共享模式冲突。
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        of(&file)
    }

    fn query<T>(file: &File, class: i32) -> io::Result<T> {
        // SAFETY: T 是与 class 对应的纯数据结构，零值合法；大小如实传入。
        unsafe {
            let mut out: T = std::mem::zeroed();
            let ok = GetFileInformationByHandleEx(
                file.as_raw_handle() as _,
                class,
                (&raw mut out).cast(),
                std::mem::size_of::<T>() as u32,
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(out)
        }
    }

    pub fn of(file: &File) -> io::Result<FileId> {
        let meta: Metadata = file.metadata()?;
        let basic: FILE_BASIC_INFO = query(file, FileBasicInfo)?;
        let standard: FILE_STANDARD_INFO = query(file, FileStandardInfo)?;
        let id: FILE_ID_INFO = query(file, FileIdInfo)?;
        let half = |at: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&id.FileId.Identifier[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let nanos = |ticks: i64| (ticks - EPOCH_DIFF_TICKS) * TICK_NANOS;
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_dir() {
            Kind::Dir
        } else {
            Kind::File { executable: false }
        };
        Ok(FileId {
            kind,
            dev: id.VolumeSerialNumber,
            ino: (half(0), half(8)),
            size: if ft.is_dir() {
                0
            } else {
                standard.EndOfFile as u64
            },
            mtime: nanos(basic.LastWriteTime),
            ctime: nanos(basic.ChangeTime),
            created: nanos(basic.CreationTime),
            mode: PERMISSION_BITS & u32::from(!meta.permissions().readonly()),
            nlink: if ft.is_file() {
                standard.NumberOfLinks
            } else {
                1
            },
            uid: 0,
            gid: 0,
            flags: meta.file_attributes(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_ordinary_change_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, "aaaa").unwrap();
        let before = FileId::read(&path).unwrap();
        assert_eq!(before, FileId::of(&File::open(&path).unwrap()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        // 同样大小，并把 mtime 恢复原样。
        let mtime = path.metadata().unwrap().modified().unwrap();
        std::fs::write(&path, "bbbb").unwrap();
        super::super::set_mtime(&path, mtime).unwrap();
        let after = FileId::read(&path).unwrap();
        assert_eq!((before.size, before.mtime), (after.size, after.mtime));
        assert_ne!(before, after);
        assert!(before.same_object(&after) && before.same_except_ctime(&after));
    }
}
