//! 事务日志：`.git/cowwt/journal/<id>`，每行是校验和加一条 JSON。
//!
//! 所属进程在整个事务期间持有文件锁；拿得到锁就说明那个进程已经不在。

use crate::lock::{Attempt, FileLock, Share};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 正在建立、还没有加锁的日志使用的扩展名。
const NEW: &str = "new";
/// 暂存区里的标记：有一批交换还没有结论，其中可能是唯一一份旧内容。内容是第几批。
///
/// 日志损坏或缺了一截时，仅凭日志看不出这件事。
const SWAPPING: &str = "swapping";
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
    /// 已经开始过的交换批次。
    #[cfg(target_os = "macos")]
    batches: usize,
}

fn checksum(json: &str) -> String {
    format!("{:016x}", xxhash_rust::xxh3::xxh3_64(json.as_bytes()))
}

/// 解读一行；校验不符时返回 `None`。
fn decode(line: &str) -> Option<Event> {
    let (sum, json) = line.split_once(' ')?;
    if sum != checksum(json) {
        return None;
    }
    serde_json::from_str(json).ok()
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
            #[cfg(target_os = "macos")]
            batches: 0,
        };
        me.append(&Event::Begin(header.clone()))?;
        std::fs::rename(&fresh, &path)?;
        me.path = path;
        Ok(me)
    }

    pub fn append(&self, event: &Event) -> Result<()> {
        let json = serde_json::to_string(event)?;
        let line = format!("{} {json}\n", checksum(&json));
        let mut file: &std::fs::File = self.file.as_ref().context("journal")?;
        Ok(file.write_all(line.as_bytes())?)
    }

    /// 即将交换一批文件。返回之后，日志与暂存区里都已记下这件事。
    #[cfg(target_os = "macos")]
    pub fn swapping(&mut self, stage: &Path, batch: &[crate::share::Swap]) -> Result<()> {
        self.append(&Event::Swapping(batch.to_vec()))?;
        self.batches += 1;
        std::fs::write(stage.join(SWAPPING), self.batches.to_string())?;
        self.sync()
    }

    /// 上一批交换已全部有结论。
    #[cfg(target_os = "macos")]
    pub fn settled(&mut self, stage: &Path) -> Result<()> {
        self.append(&Event::Settled)?;
        Ok(std::fs::remove_file(stage.join(SWAPPING))?)
    }

    /// 只有交换文件之前需要：断电后仍能知道每个文件原来的位置。
    #[cfg(target_os = "macos")]
    fn sync(&self) -> Result<()> {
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

/// 不能据此收尾的日志。
pub struct Broken {
    /// 日志；读取失败时是读不到的那个文件或目录。
    pub path: PathBuf,
    /// 从日志里得知的暂存区。
    pub stage: Option<PathBuf>,
    /// 读取时遇到的错误；`None` 表示读到了，但内容已损坏或不完整。
    pub error: Option<io::Error>,
}

impl Broken {
    fn unreadable(path: PathBuf, error: io::Error) -> Self {
        Self {
            path,
            stage: None,
            error: Some(error),
        }
    }
}

/// 解读 `path` 处日志的内容；有任何损坏或缺失、因而不能据此收尾时返回错误。
fn parse(path: &Path, text: &str) -> Result<(Header, Vec<Event>), Broken> {
    let broken = |stage| Broken {
        path: path.to_path_buf(),
        stage,
        error: None,
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    // 每条记录以换行结尾。末尾多出的半行，可能是写到一半被终止，此时对应的动作还没有开始；
    // 也可能是写好之后才损坏的，由下面的标记区分。
    let torn = lines.pop().is_some_and(|rest| !rest.is_empty());
    let mut events = lines.into_iter().map(decode);
    let Some(Some(Event::Begin(header))) = events.next() else {
        return Err(broken(None));
    };
    let Some(events) = events.collect::<Option<Vec<Event>>>() else {
        return Err(broken(Some(header.stage)));
    };
    let batches = events
        .iter()
        .filter(|e| matches!(e, Event::Swapping(_)))
        .count();
    let settled = !matches!(
        events
            .iter()
            .rfind(|e| matches!(e, Event::Swapping(_) | Event::Settled)),
        Some(Event::Swapping(_))
    );
    match std::fs::read_to_string(header.stage.join(SWAPPING)) {
        // 没有悬而未决的交换。
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // 标记的这一批必须在日志里，而且没有丢掉后面的记录。
        Ok(n) if n.parse() == Ok(batches) && !(torn && settled) => {}
        // 读不到标记，就无从知道日志有没有少掉记录。
        Err(e) if e.kind() != io::ErrorKind::InvalidData => {
            let marker = header.stage.join(SWAPPING);
            let listed = std::fs::read_dir(&header.stage).is_ok();
            let at = if listed { marker } else { header.stage };
            return Err(Broken::unreadable(at, e));
        }
        _ => return Err(broken(Some(header.stage))),
    }
    Ok((header, events))
}

/// 所属进程已经不在的日志，以及其中损坏或不完整的那些。
///
/// 日志是找到暂存区的唯一线索，读不懂也不能删除。
pub fn abandoned(state_dir: &Path) -> (Vec<Abandoned>, Vec<Broken>) {
    let (mut out, mut broken) = (Vec::new(), Vec::new());
    let home = dir(state_dir);
    let entries = match std::fs::read_dir(&home) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (out, broken),
        Err(e) => {
            broken.push(Broken::unreadable(home, e));
            return (out, broken);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                broken.push(Broken::unreadable(home.clone(), e));
                continue;
            }
        };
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
        let lock = match FileLock::existing(&path, Share::Exclusive) {
            Some(Attempt::Taken(lock)) => lock,
            // 还在运行，或刚好收尾完毕。
            Some(Attempt::Busy) | None => continue,
            Some(Attempt::Unopenable(e)) => {
                broken.push(Broken::unreadable(path, e));
                continue;
            }
        };
        // 加锁之前别的进程可能刚好处理完并删除了它。
        if !path.exists() {
            continue;
        }
        let text = lock.read_to_string().map_err(|e| Broken {
            path: path.clone(),
            stage: None,
            // 不是文字说明内容已损坏。
            error: Some(e).filter(|e| e.kind() != io::ErrorKind::InvalidData),
        });
        let (header, events) = match text.and_then(|text| parse(&path, &text)) {
            Ok(parsed) => parsed,
            Err(e) => {
                broken.push(e);
                continue;
            }
        };
        out.push(Abandoned {
            id: entry.file_name().to_string_lossy().into_owned(),
            header,
            events,
            path,
            _lock: lock,
        });
    }
    (out, broken)
}
