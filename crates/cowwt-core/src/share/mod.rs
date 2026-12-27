//! 让两个已经存在、内容相同的文件共享数据块。
//!
//! 三个平台的能力不同，协议也不同，但都不会让目标上的并发写入丢失：
//! Linux 由内核在锁内比较并共享；Windows 在独占句柄内完成；
//! macOS 先交换、再判定旧文件是否仍被使用，见 `macos.rs`。
#![allow(clippy::disallowed_methods)]

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows.rs"]
mod imp;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::*;

    pub const PROTOCOL: &str = "none";

    pub fn run(_: &Repo, _: &mut Txn, _: &Path, pairs: &[Pair]) -> Result<Vec<Done>> {
        Ok(pairs.iter().map(|_| Outcome::Unsupported.into()).collect())
    }
}

#[cfg(target_os = "macos")]
pub use imp::settle_abandoned;

use crate::fs::FileId;
use crate::git::Repo;
use crate::txn::Txn;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 每批处理的文件数。批次之间会让位给前台操作。
const BATCH: usize = 2048;
#[cfg(any(target_os = "linux", windows))]
/// 单次比较并共享的长度上限，也是 Btrfs 一次去重的上限。
const CHUNK: u64 = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 本次新共享。
    Shared,
    /// 原本就共享。
    Already,
    /// 内容不同。
    Different,
    /// 正在被使用或刚被改动，保持原样。
    Busy,
    /// 文件的属性或所在文件系统不允许处理。
    Unsupported,
    /// 处理期间出现了两个版本，都已保留。
    Conflict,
}

/// 一对可能相同的文件，身份取自扫描时。
#[derive(Debug, Clone)]
pub struct Pair {
    pub from: PathBuf,
    pub from_id: FileId,
    /// 相对目标工作区的路径。
    pub rel: PathBuf,
    pub to_id: FileId,
}

/// 单个文件的处理结果。
#[derive(Debug)]
pub struct Done {
    pub outcome: Outcome,
    /// 处理后目标文件的身份；处理期间又被改动时为 `None`。
    pub after: Option<FileId>,
    pub error: Option<String>,
}

impl From<Outcome> for Done {
    fn from(outcome: Outcome) -> Self {
        Self {
            outcome,
            after: None,
            error: None,
        }
    }
}

impl Done {
    /// 单个文件失败不影响其他文件，只记下原因。
    fn failed(rel: &Path, e: &anyhow::Error) -> Self {
        Self {
            outcome: Outcome::Unsupported,
            after: None,
            error: Some(format!("{}: {e:#}", rel.display())),
        }
    }
}

/// 一次交换的收据，写入日志。只有 macOS 使用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Swap {
    /// 在暂存区里的文件名。
    pub slot: usize,
    pub rel: PathBuf,
    pub old: FileId,
    pub clone: FileId,
    /// 旧文件内容与扩展属性的摘要，各分为高低两半。
    pub content: (u64, u64),
    pub attributes: (u64, u64),
}

/// 当前平台使用的去重协议，仅用于展示。
pub fn protocol() -> &'static str {
    imp::PROTOCOL
}

/// 逐对处理，每一对完成后调用一次 `done`；中途出错或中断时，已完成的部分都已经报告。
/// `between` 在每批之前调用，用来让位给前台操作。
pub fn run(
    repo: &Repo,
    txn: &mut Txn,
    root: &Path,
    pairs: &[Pair],
    between: impl Fn() -> Result<()>,
    mut done: impl FnMut(&Pair, Done),
) -> Result<()> {
    for batch in pairs.chunks(BATCH) {
        between()?;
        for (pair, result) in batch.iter().zip(imp::run(repo, txn, root, batch)?) {
            done(pair, result);
        }
    }
    Ok(())
}
