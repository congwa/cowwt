//! macOS：批量交换加事后判定。
//!
//! APFS 没有原地去重接口，文件租约也不对普通用户开放，因此只能用克隆替换原文件。
//! 替换前无法确定有没有人正打开着它；替换后旧文件离开了路径，持有者只会减少，
//! 这时查到的“无人持有”才是最终结论。仍被持有的一律换回原处。

use super::{Done, Outcome, Pair, Swap};
use crate::fs::{
    bulk::UF_COMPRESSED, clone_handle, holders, meta, open_nofollow, remove_any, swap, FileId,
};
use crate::git::Repo;
use crate::sched::{self, Channel};
use crate::txn::{recovered, Txn};
use crate::{checkpoint, interrupt};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use xxhash_rust::xxh3::Xxh3;

pub const PROTOCOL: &str = "clonefile + renamex_np(RENAME_SWAP)";

const BUFFER: usize = 128 * 1024;
/// 不可变、只能追加、透明压缩、受系统保护，以及内容尚在云端的文件都不处理。
const UNTOUCHABLE: u32 = libc::UF_IMMUTABLE
    | libc::UF_APPEND
    | libc::SF_IMMUTABLE
    | libc::SF_APPEND
    | UF_COMPRESSED
    | UF_DATAVAULT
    | SF_RESTRICTED
    | SF_DATALESS;
const UF_DATAVAULT: u32 = 0x80;
const SF_RESTRICTED: u32 = 0x0008_0000;
const SF_DATALESS: u32 = 0x4000_0000;

fn halves(v: u128) -> (u64, u64) {
    ((v >> 64) as u64, v as u64)
}

/// 逐块比较，相同时返回内容摘要。
fn same_content(a: &mut File, b: &mut File) -> io::Result<Option<u128>> {
    let (mut x, mut y) = ([0u8; BUFFER], [0u8; BUFFER]);
    let mut h = Xxh3::new();
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok((b.read(&mut y)? == 0).then(|| h.digest128()));
        }
        match b.read_exact(&mut y[..n]) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        }
        if x[..n] != y[..n] {
            return Ok(None);
        }
        h.update(&y[..n]);
    }
}

fn content_digest(file: &mut File) -> io::Result<u128> {
    let mut buf = [0u8; BUFFER];
    let mut h = Xxh3::new();
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(h.digest128()),
            n => h.update(&buf[..n]),
        }
    }
}

/// 在暂存区里做好替换品：内容来自源的克隆，元数据来自目标。
fn prepare(slot: usize, pair: &Pair, root: &Path, stage: &Path) -> Result<Result<Swap, Outcome>> {
    let flags = pair.from_id.flags | pair.to_id.flags;
    if pair.to_id.nlink > 1 || flags & UNTOUCHABLE != 0 {
        return Ok(Err(Outcome::Unsupported));
    }
    let from = open_nofollow(&pair.from)?;
    if FileId::of(&from)? != pair.from_id {
        return Ok(Err(Outcome::Busy));
    }
    let staged = stage.join(slot.to_string());
    clone_handle(&from, &staged)?;
    drop(from);

    let mut target = open_nofollow(&root.join(&pair.rel))?;
    let mut clone = open_nofollow(&staged)?;
    // 克隆是私有的快照，比较期间源再怎么变化都不影响结论。
    let same = same_content(&mut clone, &mut target)?;
    if FileId::of(&target)? != pair.to_id {
        return Ok(Err(Outcome::Busy));
    }
    let Some(content) = same else {
        return Ok(Err(Outcome::Different));
    };
    let Ok((clone, attributes)) = meta::replace(&target, &pair.to_id, &clone) else {
        return Ok(Err(Outcome::Unsupported));
    };
    Ok(Ok(Swap {
        slot,
        rel: pair.rel.clone(),
        old: pair.to_id,
        clone,
        content: halves(content),
        attributes: halves(attributes),
    }))
}

/// 该路径上此刻是不是指定的对象。
fn is_at(path: &Path, id: &FileId) -> bool {
    FileId::read(path).is_ok_and(|now| now.same_object(id))
}

/// 交换后立即核对换出的是不是比较过的文件；不是则说明期间有人原子保存，马上换回。
fn exchange(s: &Swap, root: &Path, stage: &Path) -> io::Result<()> {
    let (staged, path) = (stage.join(s.slot.to_string()), root.join(&s.rel));
    swap(&staged, &path)?;
    if !is_at(&staged, &s.old) && is_at(&path, &s.clone) {
        swap(&staged, &path)?;
    }
    Ok(())
}

/// 文件自记录以来是否毫无变化。改名会更新 ctime，因此比对的是内容。
fn unchanged(path: &Path, id: &FileId, s: &Swap) -> io::Result<bool> {
    let mut file = open_nofollow(path)?;
    let before = FileId::of(&file)?;
    Ok(before.same_object(id)
        && before.same_except_ctime(id)
        && halves(content_digest(&mut file)?) == s.content
        && halves(meta::digest(&file)?) == s.attributes
        && FileId::of(&file)? == before)
}

fn keys<'a>(ids: impl Iterator<Item = &'a FileId>) -> HashSet<(u64, u64)> {
    ids.map(|id| (id.dev, id.ino.0)).collect()
}

/// 对交换过的一批文件逐个作出结论。执行到一半被终止后，可以用同样的收据再执行一次。
fn settle(
    repo: &Repo,
    id: &str,
    root: &Path,
    stage: &Path,
    batch: &[Swap],
) -> Result<Vec<(Outcome, Option<FileId>)>> {
    // 停在中途会让路径上留着尚未判定的内容。
    let _shield = interrupt::shield();
    let held = holders::writable(&keys(batch.iter().map(|s| &s.old)), &HashSet::new());
    checkpoint::reach("compact.judging");
    let is_held = |id: &FileId, held: &HashSet<(u64, u64)>| held.contains(&(id.dev, id.ino.0));

    // 第一轮：无人持有且毫无变化的旧文件可以删除，其余换回。
    let first = sched::map(Channel::Metadata, batch.iter().collect(), |s| {
        let (staged, path) = (stage.join(s.slot.to_string()), root.join(&s.rel));
        let Ok(now) = FileId::read(&staged) else {
            // 收尾时重复执行：这一个上次已经处理完。
            return Ok(Some((Outcome::Busy, None)));
        };
        if now.same_object(&s.clone) {
            // 没有换成，或者已经换回，留给第二轮判定替换品能否删除。
            return Ok(None);
        }
        if !is_held(&s.old, &held) && unchanged(&staged, &s.old, s).unwrap_or(false) {
            remove_any(&staged)?;
            let after = FileId::read(&path).ok();
            let ours = after.filter(|a| a.same_object(&s.clone));
            let outcome = if ours.is_some() {
                Outcome::Shared
            } else {
                Outcome::Busy
            };
            return Ok(Some((
                outcome,
                ours.filter(|a| a.same_except_ctime(&s.clone)),
            )));
        }
        // 路径刚好被删除时交换会失败，此时旧文件仍在暂存区，同样移入保留区。
        if is_at(&path, &s.clone) && swap(&staged, &path).is_ok() {
            if is_at(&staged, &s.clone) {
                return Ok(None);
            }
            // 换回的瞬间路径上又换成了别人的新版本，让新版本留在路径上。
            let _ = swap(&staged, &path);
        }
        recovered::keep(repo, id, root, &s.rel, &staged)?;
        Ok(Some((Outcome::Conflict, None)))
    })?;

    // 第二轮：换下来的替换品曾短暂出现在路径上，同样可能已被打开或写入。
    let returned: Vec<&Swap> = batch
        .iter()
        .zip(&first)
        .filter(|(_, done)| done.is_none())
        .map(|(s, _)| s)
        .collect();
    let held = holders::writable(&keys(returned.iter().map(|s| &s.clone)), &HashSet::new());
    let mut second = HashMap::new();
    for s in returned {
        let staged = stage.join(s.slot.to_string());
        let outcome =
            if !is_held(&s.clone, &held) && unchanged(&staged, &s.clone, s).unwrap_or(false) {
                remove_any(&staged)?;
                Outcome::Busy
            } else {
                recovered::keep(repo, id, root, &s.rel, &staged)?;
                Outcome::Conflict
            };
        second.insert(s.slot, outcome);
    }
    Ok(batch
        .iter()
        .zip(first)
        .map(|(s, done)| {
            done.unwrap_or_else(|| (second.remove(&s.slot).unwrap_or(Outcome::Busy), None))
        })
        .collect())
}

pub fn run(repo: &Repo, txn: &mut Txn, root: &Path, pairs: &[Pair]) -> Result<Vec<Done>> {
    let stage = txn.stage().to_path_buf();
    let items: Vec<(usize, &Pair)> = pairs.iter().enumerate().collect();
    // 主要是读取与比较内容。
    let prepared = sched::map(Channel::Read, items, |(slot, pair)| {
        let result = prepare(slot, pair, root, &stage);
        if !matches!(result, Ok(Ok(_))) {
            remove_any(&stage.join(slot.to_string()))?;
        }
        Ok(result)
    })?;
    let mut out: Vec<Option<Done>> = Vec::with_capacity(pairs.len());
    let mut batch = Vec::new();
    for (result, pair) in prepared.into_iter().zip(pairs) {
        out.push(match result {
            Ok(Ok(swap)) => {
                batch.push(swap);
                None
            }
            Ok(Err(outcome)) => Some(outcome.into()),
            // 刚被删除的文件不需要处理。
            Err(e) if is_missing(&e) => Some(Outcome::Busy.into()),
            Err(e) => Some(Done::failed(&pair.rel, &e)),
        });
    }
    checkpoint::reach("compact.compared");
    if !batch.is_empty() {
        txn.swapping(&batch)?;
        // 从这里到得出结论为止不响应中断：路径上暂时不是最终内容。
        let shield = interrupt::shield();
        let failed = sched::map(Channel::Metadata, batch.iter().collect(), |s| {
            Ok(exchange(s, root, &stage).err())
        })?;
        drop(shield);
        checkpoint::reach("compact.swapped");
        let settled = settle(repo, txn.id(), root, &stage, &batch)?;
        txn.settled()?;
        checkpoint::reach("compact.settled");
        for ((s, (outcome, after)), error) in batch.iter().zip(settled).zip(failed) {
            let mut done = Done {
                outcome,
                after,
                error: None,
            };
            match error {
                // 目录只读，或 ACL 禁止替换这个文件。
                Some(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    done.outcome = Outcome::Unsupported;
                }
                // 刚好被删除，没有什么需要处理。
                Some(e) if e.kind() == io::ErrorKind::NotFound => {}
                Some(e) => done.error = Some(format!("{}: {e}", s.rel.display())),
                None => {}
            }
            out[s.slot] = Some(done);
        }
    }
    Ok(out
        .into_iter()
        .map(|d| d.unwrap_or_else(|| Outcome::Busy.into()))
        .collect())
}

fn is_missing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// 收尾被终止的一批交换，返回冲突数量。
pub fn settle_abandoned(
    repo: &Repo,
    id: &str,
    stage: &Path,
    root: &Path,
    batch: &[Swap],
) -> Result<usize> {
    // 重启后同一个卷的设备号可能不同。
    let Ok(dev) = FileId::read(stage).map(|id| id.dev) else {
        return Ok(0);
    };
    let mut batch = batch.to_vec();
    for s in &mut batch {
        s.old.dev = dev;
        s.clone.dev = dev;
    }
    let done = settle(repo, id, root, stage, &batch)?;
    Ok(done.iter().filter(|(o, _)| *o == Outcome::Conflict).count())
}
