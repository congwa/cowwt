//! 持有热基线的某一代：持有期间它不会被清理。

use crate::facts::baseline::{self, Generation, Reading, Record};
use crate::facts::Donor;
use crate::git::Repo;
use crate::lock::{Attempt, FileLock, Patience, Share};
use cowwt_decide::protocol;
use std::time::Duration;

/// 刚好碰上切换与清理时，重新读取的次数。
const TRIES: usize = 5;
/// 两次之间稍停，否则几次可能都落在同一次清理里。
const PAUSE: Duration = Duration::from_millis(2);

pub(crate) struct Pinned {
    pub at: Generation,
    pub record: Record,
    lock: Option<FileLock>,
}

impl Pinned {
    pub fn donor(&self, repo: &Repo) -> Donor {
        Donor::from_generation(repo, &self.at, &self.record)
    }

    /// 内容已经不再需要，允许清理。
    pub fn release(&mut self) {
        self.lock = None;
    }
}

/// 持有当前的热基线。没有热基线，或者一直对不上时返回 `None`：少了它只影响快慢。
pub(crate) fn hold(repo: &Repo) -> Option<Pinned> {
    for nth in 0..TRIES {
        if nth > 0 {
            std::thread::sleep(PAUSE);
        }
        let Reading::Current(record) = baseline::read(repo) else {
            return None;
        };
        let at = Generation::named(repo, &record.generation);
        let lock = match FileLock::existing(&at.pin(), Share::Shared) {
            Some(Attempt::Taken(lock)) => lock,
            Some(Attempt::Unopenable(e)) => {
                crate::ui::detail(&format!("{}: {e}", at.pin().display()));
                return None;
            }
            // 刚好被清理或正在清理，重新读取。
            Some(Attempt::Busy) | None => continue,
        };
        // 加锁之后再读一次：清理到一半被强制终止的一代，文件与残缺的目录都还在。
        let is_current = matches!(baseline::read(repo), Reading::Current(now)
            if now.generation == record.generation);
        if protocol::is_pinned(lock.is_at(&at.pin()), at.dir().is_dir(), is_current) {
            return Some(Pinned {
                at,
                record,
                lock: Some(lock),
            });
        }
    }
    None
}

/// 刚建立的一代，由建立它的命令持有到切换之后。
pub(crate) struct Fresh {
    pub at: Generation,
    lock: FileLock,
}

impl Fresh {
    /// 先持有 `.pin` 再建立目录，清理方才不会把它当成没有人要的。
    pub fn create(repo: &Repo) -> std::io::Result<Self> {
        for _ in 0..TRIES {
            // 每次都换一个从来没有用过的代号：清理方可能已经盯上了刚才那一个。
            let at = Generation::fresh(repo);
            match FileLock::lock(&at.pin(), Share::Shared, Patience::None) {
                Attempt::Taken(lock) if lock.is_at(&at.pin()) => {
                    std::fs::create_dir(at.dir())?;
                    return Ok(Self { at, lock });
                }
                Attempt::Taken(_) | Attempt::Busy => {}
                Attempt::Unopenable(e) => return Err(e),
            }
        }
        Err(std::io::ErrorKind::ResourceBusy.into())
    }

    pub fn is_in_place(&self) -> bool {
        self.lock.is_at(&self.at.pin())
    }
}
