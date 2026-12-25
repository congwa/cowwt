//! 事务日志：`.git/cowwt/journal/<id>`，每行一条 JSON。
//!
//! 所属进程在整个事务期间持有文件锁；拿得到锁就说明那个进程已经不在。

use crate::lock::FileLock;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 正在建立、还没有加锁的日志使用的扩展名。
const NEW: &str = "new";
/// 建立日志只需片刻，超过这么久说明进程已经不在。
const STALE_NEW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub stage: PathBuf,
    /// 正在创建或处理的目录。
    pub target: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Event {
    Begin(Header),
    /// 新工作区在 `.git/worktrees/` 下的登记及其标记。
    Claimed {
        dir: PathBuf,
        token: String,
    },
    /// 目标目录已经完整可用。
    Usable,
    /// 目标目录即将移入暂存区等待判定。
    Quarantined,
    /// 即将交换的一批文件。
    Swapping(Vec<crate::share::Swap>),
    Settled,
}

pub struct Journal {
    file: Option<File>,
    path: PathBuf,
    keep: bool,
}

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("journal")
}

impl Journal {
    pub fn create(state_dir: &Path, id: &str, header: &Header) -> Result<Self> {
        let dir = dir(state_dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(id);
        let fresh = path.with_extension(NEW);
        // 加锁并写好开头之后才以正式名字出现，别人看不到没有锁的日志。
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&fresh)?;
        file.lock()?;
        let mut me = Self {
            file: Some(file),
            path: fresh.clone(),
            keep: false,
        };
        me.append(&Event::Begin(header.clone()))?;
        std::fs::rename(&fresh, &path)?;
        me.path = path;
        Ok(me)
    }

    pub fn append(&mut self, event: &Event) -> Result<()> {
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        let mut file = self.file.as_ref().context("journal")?;
        Ok(file.write_all(&line)?)
    }

    /// 只有交换文件之前需要：断电后仍能知道每个文件原来的位置。
    #[cfg(target_os = "macos")]
    pub fn sync(&self) -> Result<()> {
        Ok(self.file.as_ref().context("journal")?.sync_data()?)
    }

    /// 结束时不删除日志。
    pub fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
        self.file = None;
    }
}

/// 所属进程已经不在的日志，持有期间别的进程不会重复处理。
pub struct Abandoned {
    pub id: String,
    pub header: Header,
    events: Vec<Event>,
    path: PathBuf,
    _lock: FileLock,
}

impl Abandoned {
    /// 已经开始、还没有结论的一批交换。
    #[cfg(target_os = "macos")]
    pub fn unsettled(&self) -> Option<&[crate::share::Swap]> {
        self.events.iter().rev().find_map(|e| match e {
            Event::Swapping(batch) => Some(Some(batch.as_slice())),
            Event::Settled => Some(None),
            _ => None,
        })?
    }

    pub fn claimed(&self) -> Option<(&Path, &str)> {
        self.events.iter().find_map(|e| match e {
            Event::Claimed { dir, token } => Some((dir.as_path(), token.as_str())),
            _ => None,
        })
    }

    /// 目标是新建的工作区，而且没有完成。
    pub fn unusable(&self) -> bool {
        !self
            .events
            .iter()
            .any(|e| matches!(e, Event::Usable | Event::Settled | Event::Swapping(_)))
    }

    pub fn delete(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 是否还有任何日志，包括正在运行的和没能收尾的。读不到时按有处理。
pub fn any(state_dir: &Path) -> bool {
    match std::fs::read_dir(dir(state_dir)) {
        Ok(mut entries) => {
            entries.any(|e| e.map_or(true, |e| e.path().extension().is_none_or(|x| x != NEW)))
        }
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// 所属进程已经不在的日志，以及其中读不出内容的那些。
///
/// 日志是找到暂存区的唯一线索，读不懂也不能删除。
pub fn abandoned(state_dir: &Path) -> (Vec<Abandoned>, Vec<PathBuf>) {
    let (mut out, mut broken) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir(state_dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == NEW) {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > STALE_NEW));
            if old {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        let Some(lock) = FileLock::existing(&path) else {
            continue;
        };
        // 加锁之前别的进程可能刚好处理完并删除了它。
        if !path.exists() {
            continue;
        }
        let Ok(text) = lock.read_to_string() else {
            broken.push(path);
            continue;
        };
        // 最后一行可能只写了一半，说明对应的动作还没有开始。
        let mut events = text.lines().map_while(|l| serde_json::from_str(l).ok());
        let Some(Event::Begin(header)) = events.next() else {
            broken.push(path);
            continue;
        };
        out.push(Abandoned {
            id: entry.file_name().to_string_lossy().into_owned(),
            header,
            events: events.collect(),
            path,
            _lock: lock,
        });
    }
    (out, broken)
}
