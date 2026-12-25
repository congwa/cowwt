//! 批量读取一个目录：名字、文件身份与共享标识一次取回。
//!
//! macOS 用 `getattrlistbulk`，每个文件不到一微秒。其他平台逐个查询：Windows 的目录
//! 枚举虽然也能带回属性，但它们可能是过期的，不能用来判断文件有没有变过。

use super::FileId;
use std::ffi::OsString;
use std::io;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Found {
    pub name: OsString,
    pub id: FileId,
    /// 数据流标识，相同即互为完整克隆；改动任意一个字节就会变化。平台不提供时为 `None`。
    pub stream: Option<u64>,
}

/// 读取期间消失的条目直接略过。
pub fn read_dir(dir: &Path) -> io::Result<Vec<Found>> {
    imp::read_dir(dir)
}

fn one(dir: &Path, name: OsString) -> io::Result<Option<Found>> {
    match FileId::read(&dir.join(&name)) {
        Ok(id) => Ok(Some(Found {
            name,
            id,
            stream: None,
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub fn read_dir(dir: &Path) -> io::Result<Vec<Found>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            out.extend(one(dir, entry?.file_name())?);
        }
        Ok(out)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::super::id::PERMISSION_BITS;
    use super::super::Kind;
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    const BUFFER: usize = 128 * 1024;
    const RETURNED_ATTRS: u32 = 0x8000_0000;
    const ERROR: u32 = 0x2000_0000;
    const NAME: u32 = 0x1;
    const DEVID: u32 = 0x2;
    const OBJTYPE: u32 = 0x8;
    const CRTIME: u32 = 0x200;
    const MODTIME: u32 = 0x400;
    const CHGTIME: u32 = 0x800;
    const OWNERID: u32 = 0x8000;
    const GRPID: u32 = 0x1_0000;
    const ACCESSMASK: u32 = 0x2_0000;
    const FLAGS: u32 = 0x4_0000;
    const FILEID: u32 = 0x200_0000;
    const BASIC: u32 = NAME
        | DEVID
        | OBJTYPE
        | CRTIME
        | MODTIME
        | CHGTIME
        | OWNERID
        | GRPID
        | ACCESSMASK
        | FLAGS
        | FILEID;
    const FILE_LINKCOUNT: u32 = 0x1;
    const FILE_DATALENGTH: u32 = 0x200;
    const EXT_CLONEID: u32 = 0x100;
    const OPT_EXTENDED: u64 = 0x20;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    /// 透明压缩的文件，长度字段的含义不同，单独查询。
    pub const UF_COMPRESSED: u32 = 0x20;

    /// 依次取出 4 字节对齐的紧凑字段。
    struct Cursor<'a>(&'a [u8], usize);

    impl Cursor<'_> {
        fn u32(&mut self) -> u32 {
            let v = self.0.get(self.1..self.1 + 4);
            self.1 += 4;
            v.map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        }
        fn u64(&mut self) -> u64 {
            let v = self.0.get(self.1..self.1 + 8);
            self.1 += 8;
            v.map_or(0, |b| {
                let mut x = [0; 8];
                x.copy_from_slice(b);
                u64::from_ne_bytes(x)
            })
        }
        fn time(&mut self) -> i64 {
            let sec = self.u64() as i64;
            sec * 1_000_000_000 + self.u64() as i64
        }
    }

    pub fn read_dir(dir: &Path) -> io::Result<Vec<Found>> {
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(dir)?;
        let mut want = libc::attrlist {
            bitmapcount: 5,
            reserved: 0,
            commonattr: RETURNED_ATTRS | ERROR | BASIC,
            volattr: 0,
            dirattr: 0,
            fileattr: FILE_LINKCOUNT | FILE_DATALENGTH,
            forkattr: EXT_CLONEID,
        };
        // u64 保证缓冲区对齐。
        let mut buf = vec![0u64; BUFFER / 8];
        let mut out = Vec::new();
        loop {
            // SAFETY: 描述符有效，属性列表与缓冲区在调用期间独占，长度如实传入。
            let n = unsafe {
                libc::getattrlistbulk(
                    handle.as_raw_fd(),
                    (&raw mut want).cast(),
                    buf.as_mut_ptr().cast(),
                    BUFFER,
                    OPT_EXTENDED,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Ok(out);
            }
            // SAFETY: 内核已写入 n 条记录，按字节读取整个缓冲区总是合法。
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), BUFFER) };
            let mut at = 0;
            for _ in 0..n {
                let len = Cursor(bytes, at).u32() as usize;
                let record = bytes
                    .get(at..at + len)
                    .filter(|r| r.len() > 24)
                    .ok_or(io::ErrorKind::InvalidData)?;
                at += len;
                let Some((name, parsed)) = parse(record) else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                match parsed {
                    Some((id, stream)) => out.push(Found { name, id, stream }),
                    None => out.extend(one(dir, name)?),
                }
            }
        }
    }

    type Parsed = Option<(FileId, Option<u64>)>;

    /// 返回名字；身份字段不全（特殊文件、不支持的文件系统）时第二项为 `None`。
    fn parse(record: &[u8]) -> Option<(OsString, Parsed)> {
        let mut c = Cursor(record, 4);
        let common = c.u32();
        let (_vol, _dir, file, fork) = (c.u32(), c.u32(), c.u32(), c.u32());
        let failed = common & ERROR != 0 && c.u32() != 0;
        if common & NAME == 0 {
            return None;
        }
        let base = c.1;
        let (offset, len) = (c.u32() as i32, c.u32() as usize);
        let start = base.checked_add_signed(offset as isize)?;
        // 长度包含结尾的 NUL。
        let raw = record.get(start..start + len.checked_sub(1)?)?;
        let name = std::ffi::OsStr::from_bytes(raw).to_owned();
        if failed || common & BASIC != BASIC {
            return Some((name, None));
        }
        let dev = c.u32();
        let object = c.u32();
        let (created, mtime, ctime) = (c.time(), c.time(), c.time());
        let (uid, gid) = (c.u32(), c.u32());
        let mode = c.u32() & PERMISSION_BITS;
        let flags = c.u32();
        let ino = c.u64();
        let (kind, nlink, size) = match object {
            VDIR => (Kind::Dir, 1, 0),
            VREG if file & (FILE_LINKCOUNT | FILE_DATALENGTH)
                == (FILE_LINKCOUNT | FILE_DATALENGTH)
                && flags & UF_COMPRESSED == 0 =>
            {
                let executable = mode & 0o100 != 0;
                (Kind::File { executable }, c.u32(), c.u64())
            }
            _ => return Some((name, None)),
        };
        let stream = (object == VREG && fork & EXT_CLONEID != 0)
            .then(|| c.u64())
            .filter(|&s| s != 0);
        let id = FileId {
            kind,
            dev: u64::from(dev),
            ino: (ino, 0),
            size,
            mtime,
            ctime,
            created,
            mode,
            nlink,
            uid,
            gid,
            flags,
        };
        Some((name, Some((id, stream))))
    }
}

#[cfg(target_os = "macos")]
pub use imp::UF_COMPRESSED;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_individual_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for i in 0..2000 {
            std::fs::write(dir.join(format!("文件-{i}")), vec![b'x'; i * 7]).unwrap();
        }
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::hard_link(dir.join("文件-3"), dir.join("hard")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::symlink("文件-1", dir.join("link")).unwrap();
            let exec = std::fs::Permissions::from_mode(0o4751);
            std::fs::set_permissions(dir.join("文件-5"), exec).unwrap();
        }
        let found = read_dir(dir).unwrap();
        assert_eq!(found.len(), std::fs::read_dir(dir).unwrap().count());
        for f in found {
            assert_eq!(f.id, FileId::read(&dir.join(&f.name)).unwrap(), "{f:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stream_tells_clones_from_copies() {
        use std::os::unix::fs::FileExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("a"), vec![b'x'; 20000]).unwrap();
        std::fs::write(dir.join("copy"), vec![b'x'; 20000]).unwrap();
        if super::super::clone_file(&dir.join("a"), &dir.join("clone")).is_err() {
            return;
        }
        let stream = |name: &str| {
            let all = read_dir(dir).unwrap();
            all.into_iter().find(|f| f.name == name).unwrap().stream
        };
        assert!(stream("a").is_some());
        assert_eq!(stream("a"), stream("clone"));
        assert_ne!(stream("a"), stream("copy"));
        let f = std::fs::File::options().write(true).open(dir.join("clone"));
        f.unwrap().write_all_at(b"y", 19000).unwrap();
        assert_ne!(stream("a"), stream("clone"));
    }
}
