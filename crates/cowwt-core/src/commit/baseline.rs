//! 热基线的切换与清理。

use crate::capture::pin::Fresh;
use crate::facts::baseline::{self, Generation, Reading, Record};
use crate::fs::write_atomic;
use crate::git::Repo;
use crate::lock::{Attempt, FileLock, Patience, Share};
use crate::ops::overlay::overlays_in_use;
use crate::{checkpoint, txn, ui};
use anyhow::{ensure, Result};
use cowwt_decide::protocol::{self, Pin};
use cowwt_decide::Step;
use cowwt_git_shim::lang::pick;

/// 切换到刚建好的一代。调用方须持有重建锁；`step` 是最后一次决定的结果。
pub(crate) fn switch(repo: &Repo, fresh: Fresh, record: &Record, step: &Step) -> Result<()> {
    checkpoint::reach("baseline.switching");
    ensure!(
        protocol::may_switch(step, fresh.is_in_place(), fresh.at.dir().is_dir()),
        pick(
            "刚建好的热基线被清理了，保留现有的",
            "the new warm baseline was cleaned up, so the current one is kept"
        )
    );
    write_atomic(
        &baseline::record_file(repo),
        &serde_json::to_vec_pretty(record)?,
    )?;
    drop(fresh);
    Ok(())
}

/// 删除当前热基线的记录，返回原来有没有。之后还要清理。
/// 调用方须持有重建锁。
pub(crate) fn forget(repo: &Repo) -> Result<bool> {
    let existed = matches!(baseline::read(repo), Reading::Current(_));
    txn::discard_state(repo, &baseline::record_file(repo))?;
    Ok(existed)
}

/// 清理旧代，返回仍被读取、建立或挂载而留下的代数。不占用重建锁，所以不会挤掉别的命令
/// 正要进行的移交；单独一代清理不了只影响它自己。
pub fn clean(repo: &Repo) -> usize {
    if !repo.state_dir().is_dir() {
        return 0;
    }
    let _active = match txn::enter(repo) {
        Ok(active) => active,
        Err(e) => {
            ui::detail(&format!("{e:#}"));
            return 0;
        }
    };
    // 先一次列完：清理期间新建立的一代不在其中。
    let all = match Generation::all(repo) {
        Ok(all) => all,
        Err(e) => {
            ui::detail(&format!("{e}"));
            return 0;
        }
    };
    let mut left = 0;
    for one in &all {
        match is_current(repo, one) {
            Some(true) => {}
            Some(false) => match clean_one(repo, one) {
                Ok(done) => left += usize::from(!done),
                Err(e) => {
                    left += 1;
                    ui::detail(&format!("{e:#}"));
                }
            },
            // 看不出哪一代是当前的，什么都不能删。
            None => return left,
        }
    }
    discard_foreign_record(repo);
    left
}

fn is_current(repo: &Repo, one: &Generation) -> Option<bool> {
    match baseline::read(repo) {
        Reading::Current(record) => Some(record.generation == one.name()),
        Reading::Foreign | Reading::Missing => Some(false),
        Reading::Unreadable => None,
    }
}

/// 0.2.0 读取与重建时都持有这把锁。立即取得，取不到就留给下一次。
fn old_version_lock(repo: &Repo) -> Option<FileLock> {
    match FileLock::lock(
        &baseline::rebuild_lock(repo),
        Share::Exclusive,
        Patience::None,
    ) {
        Attempt::Taken(lock) => Some(lock),
        Attempt::Busy | Attempt::Unopenable(_) => None,
    }
}

fn clean_one(repo: &Repo, one: &Generation) -> Result<bool> {
    let path = one.pin();
    // 一直持有到删完为止。
    let (pin, _held) = match FileLock::existing(&path, Share::Exclusive) {
        None => (Pin::Missing, None),
        Some(Attempt::Busy) => (Pin::Busy, None),
        Some(Attempt::Unopenable(e)) => {
            ui::detail(&format!("{}: {e}", path.display()));
            (Pin::Unopenable, None)
        }
        // 另一个命令刚好清理掉了它。
        Some(Attempt::Taken(lock)) if !lock.is_at(&path) => return Ok(true),
        Some(Attempt::Taken(lock)) => (Pin::Taken, Some(lock)),
    };
    let old = (pin == Pin::Missing).then(|| old_version_lock(repo));
    let has_rebuild_lock = old.as_ref().is_some_and(Option::is_some);
    // 拿到之后才读取，读到的才作数。
    let current = is_current(repo, one).unwrap_or(true);
    let mounted = overlays_in_use(repo)
        .iter()
        .any(|lower| lower.starts_with(one.dir()));
    if !protocol::may_clean(pin, current, mounted, has_rebuild_lock) {
        return Ok(current);
    }
    checkpoint::reach("baseline.cleaning");
    // 先删目录再删 `.pin`：中途被终止时 `.pin` 还在，下一次接着完成。
    txn::discard_state(repo, one.dir())?;
    checkpoint::reach("baseline.cleaned-tree");
    txn::discard_state(repo, &path)?;
    Ok(true)
}

/// 旧格式的记录不再有用。
fn discard_foreign_record(repo: &Repo) {
    if !matches!(baseline::read(repo), Reading::Foreign) {
        return;
    }
    let Some(_lock) = old_version_lock(repo) else {
        return;
    };
    // 拿到锁之前可能刚好重建好了。
    if matches!(baseline::read(repo), Reading::Foreign) {
        let _ = txn::discard_state(repo, &baseline::record_file(repo));
    }
}
