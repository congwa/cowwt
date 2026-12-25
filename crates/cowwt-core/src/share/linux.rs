//! Linux：`FIDEDUPERANGE`。内核锁住两个文件，比较内容相同后才共享数据块。
//!
//! 不更换 inode，不影响已打开的句柄、扩展属性与时间戳，也没有竞争窗口。

use super::{Done, Outcome, Pair, CHUNK};
use crate::checkpoint;
use crate::fs::{extents, open_nofollow, FileId};
use crate::git::Repo;
use crate::sched::{self, Channel};
use crate::txn::Txn;
use anyhow::Result;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const PROTOCOL: &str = "ioctl(FIDEDUPERANGE)";

/// `_IOWR(0x94, 54, struct file_dedupe_range)`
const FIDEDUPERANGE: u64 = 0xC018_9436;
const DIFFERS: i32 = 1;

#[repr(C)]
struct Request {
    src_offset: u64,
    src_length: u64,
    dest_count: u16,
    reserved1: u16,
    reserved2: u32,
    dest_fd: i64,
    dest_offset: u64,
    bytes_deduped: u64,
    status: i32,
    reserved3: u32,
}

/// 去重需要目标的写权限；正在执行的程序或只读文件，所有者仍可用只读句柄操作。
fn open_target(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .or_else(|_| open_nofollow(path))
}

fn dedupe(from: &File, to: &File, size: u64) -> io::Result<Outcome> {
    let mut offset = 0;
    while offset < size {
        let mut request = Request {
            src_offset: offset,
            src_length: (size - offset).min(CHUNK),
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
            dest_fd: i64::from(to.as_raw_fd()),
            dest_offset: offset,
            bytes_deduped: 0,
            status: 0,
            reserved3: 0,
        };
        // SAFETY: 布局与内核 file_dedupe_range 加一个 file_dedupe_range_info 一致，两个描述符有效。
        let rc = unsafe { libc::ioctl(from.as_raw_fd(), FIDEDUPERANGE as _, &mut request) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        match request.status {
            DIFFERS => return Ok(Outcome::Different),
            s if s < 0 => return Err(io::Error::from_raw_os_error(-s)),
            _ if request.bytes_deduped == 0 => return Ok(Outcome::Unsupported),
            _ => offset += request.bytes_deduped,
        }
    }
    Ok(Outcome::Shared)
}

fn one(pair: &Pair, root: &Path) -> Result<Done> {
    let from = open_nofollow(&pair.from)?;
    let to = open_target(&root.join(&pair.rel))?;
    let (a, b) = (FileId::of(&from)?, FileId::of(&to)?);
    if a.size != b.size || b != pair.to_id {
        return Ok(Outcome::Busy.into());
    }
    let known = extents(&from)?.filter(|list| !list.is_empty());
    let outcome = if known.is_some() && known == extents(&to)? {
        Outcome::Already
    } else {
        match dedupe(&from, &to, b.size) {
            Ok(outcome) => outcome,
            Err(e) => match e.raw_os_error() {
                Some(
                    libc::EOPNOTSUPP
                    | libc::ENOTTY
                    | libc::EINVAL
                    | libc::EXDEV
                    | libc::EPERM
                    | libc::EACCES
                    | libc::EROFS,
                ) => Outcome::Unsupported,
                Some(libc::ETXTBSY | libc::EBUSY | libc::EAGAIN) => Outcome::Busy,
                _ => return Err(e.into()),
            },
        }
    };
    // 去重不更新任何时间戳；身份变了说明刚被别的程序写过，不能再当作比较过的内容。
    let after = Some(FileId::of(&to)?).filter(|now| *now == pair.to_id);
    Ok(Done {
        after,
        ..outcome.into()
    })
}

pub fn run(_: &Repo, _: &mut Txn, root: &Path, pairs: &[Pair]) -> Result<Vec<Done>> {
    checkpoint::reach("compact.compared");
    sched::map(Channel::Read, pairs.iter().collect(), |pair| {
        Ok(one(pair, root).unwrap_or_else(|e| Done::failed(&pair.rel, &e)))
    })
}
