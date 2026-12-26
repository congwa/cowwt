//! Windows ReFS：独占打开目标，比较后用块克隆把相同的数据换成共享的。
//!
//! 文件身份、ACL 与硬链接都不变。其他进程持有任何句柄时独占打开会失败，直接跳过。

use super::{Done, Outcome, Pair, CHUNK};
use crate::checkpoint;
use crate::fs::{self, clone_handle, open_nofollow, remove_any, FileId};
use crate::git::Repo;
use crate::sched::{self, Channel};
use crate::txn::Txn;
use anyhow::Result;
use std::fs::{File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
use std::path::Path;

pub const PROTOCOL: &str = "FSCTL_DUPLICATE_EXTENTS_TO_FILE";

const BUFFER: usize = 128 * 1024;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;
const ERROR_USER_MAPPED_FILE: i32 = 1224;

/// 不允许任何其他句柄同时存在。
fn open_alone(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn same_range(a: &mut File, b: &mut File, at: u64, len: u64) -> io::Result<bool> {
    let (mut x, mut y) = (vec![0u8; BUFFER], vec![0u8; BUFFER]);
    a.seek(SeekFrom::Start(at))?;
    b.seek(SeekFrom::Start(at))?;
    let mut left = len;
    while left > 0 {
        let n = left.min(BUFFER as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

/// 每段单独独占一次，大文件不会被长时间占住。各段的比较与共享都在同一次独占之内。
fn dedupe(clone: &mut File, path: &Path, expected: &FileId) -> io::Result<(Outcome, FileId)> {
    let mut offset = 0;
    let mut known = *expected;
    while offset < expected.size {
        let mut target = open_alone(path)?;
        if FileId::of(&target)? != known {
            return Ok((Outcome::Busy, known));
        }
        let len = (expected.size - offset).min(CHUNK);
        if !same_range(clone, &mut target, offset, len)? {
            return Ok((Outcome::Different, known));
        }
        let meta = target.metadata()?;
        fs::share_range(clone, &target, path, offset, len, expected.size)?;
        // 内容没有变，时间也不应当变。
        let mut times = FileTimes::new().set_modified(meta.modified()?);
        if let Ok(t) = meta.accessed() {
            times = times.set_accessed(t);
        }
        if let Ok(t) = meta.created() {
            times = times.set_created(t);
        }
        target.set_times(times)?;
        known = FileId::of(&target)?;
        offset += len;
    }
    Ok((Outcome::Shared, known))
}

fn one(slot: usize, pair: &Pair, root: &Path, stage: &Path) -> Result<Done> {
    let staged = stage.join(slot.to_string());
    let from = open_nofollow(&pair.from)?;
    if FileId::of(&from)? != pair.from_id {
        return Ok(Outcome::Busy.into());
    }
    // 先取得源的私有快照，之后源可以随意改动。
    if clone_handle(&from, &staged).is_err() {
        return Ok(Outcome::Unsupported.into());
    }
    drop(from);
    let mut clone = File::open(&staged)?;
    match dedupe(&mut clone, &root.join(&pair.rel), &pair.to_id) {
        Ok((outcome, after)) => Ok(Done {
            after: Some(after),
            ..outcome.into()
        }),
        Err(e) => match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_USER_MAPPED_FILE) => {
                Ok(Outcome::Busy.into())
            }
            Some(ERROR_ACCESS_DENIED) => Ok(Outcome::Unsupported.into()),
            _ => Err(e.into()),
        },
    }
}

pub fn run(_: &Repo, txn: &mut Txn, root: &Path, pairs: &[Pair]) -> Result<Vec<Done>> {
    let stage = txn.stage();
    checkpoint::reach("compact.compared");
    let items = pairs.iter().enumerate().collect();
    sched::map(Channel::Read, items, |(slot, pair): (usize, &Pair)| {
        let done = one(slot, pair, root, stage).unwrap_or_else(|e| Done::failed(&pair.rel, &e));
        remove_any(&stage.join(slot.to_string()))?;
        Ok(done)
    })
}
