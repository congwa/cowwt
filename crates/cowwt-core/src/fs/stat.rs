//! 与 git 索引字段对应的文件状态。只用于读写索引，判断文件是否变过请用 [`FileId`]。

use super::FileId;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
        Ok(Self::from(&FileId::read(path)?))
    }
}

impl From<&FileId> for Stat {
    fn from(id: &FileId) -> Self {
        const NANOS: i64 = 1_000_000_000;
        let split = |t: i64| (t.div_euclid(NANOS) as u32, t.rem_euclid(NANOS) as u32);
        // git for Windows 不记录 dev/ino/uid/gid，ctime 字段存的是创建时间。
        let (ctime, dev, ino) = if cfg!(windows) {
            (id.created, 0, 0)
        } else {
            (id.ctime, id.dev as u32, id.ino.0 as u32)
        };
        Self {
            ctime: split(ctime),
            mtime: split(id.mtime),
            dev,
            ino,
            uid: id.uid,
            gid: id.gid,
            size: id.size as u32,
            kind: id.kind,
        }
    }
}
