//! 与 git 索引字段对应的文件状态。

use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File { executable: bool },
    Symlink,
    Dir,
    Other,
}

/// 索引里的数值都按 32 位截断保存，这里保持一致以便直接比较。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub ctime: (u32, u32),
    pub mtime: (u32, u32),
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
    pub kind: Kind,
}

impl Stat {
    pub fn read(path: &Path) -> io::Result<Self> {
        let meta = path.symlink_metadata()?;
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_dir() {
            Kind::Dir
        } else if ft.is_file() {
            Kind::File {
                executable: executable(&meta),
            }
        } else {
            Kind::Other
        };
        Ok(Self::fill(&meta, kind))
    }

    #[cfg(unix)]
    fn fill(m: &std::fs::Metadata, kind: Kind) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            ctime: (m.ctime() as u32, m.ctime_nsec() as u32),
            mtime: (m.mtime() as u32, m.mtime_nsec() as u32),
            dev: m.dev() as u32,
            ino: m.ino() as u32,
            uid: m.uid(),
            gid: m.gid(),
            size: m.size() as u32,
            kind,
        }
    }

    /// git for Windows 不记录 dev/ino/uid/gid，ctime 取创建时间。
    #[cfg(windows)]
    fn fill(m: &std::fs::Metadata, kind: Kind) -> Self {
        use std::os::windows::fs::MetadataExt;
        const TICKS_PER_SEC: u64 = 10_000_000;
        const NANOS_PER_TICK: u64 = 100;
        const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
        let split = |t: u64| {
            (
                (t / TICKS_PER_SEC).wrapping_sub(EPOCH_DIFF_SECS) as u32,
                ((t % TICKS_PER_SEC) * NANOS_PER_TICK) as u32,
            )
        };
        Self {
            ctime: split(m.creation_time()),
            mtime: split(m.last_write_time()),
            dev: 0,
            ino: 0,
            uid: 0,
            gid: 0,
            size: m.file_size() as u32,
            kind,
        }
    }
}

#[cfg(unix)]
fn executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o100 != 0
}

#[cfg(windows)]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}
