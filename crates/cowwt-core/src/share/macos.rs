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
use anyhow::{Context, Result};
use cowwt_git_shim::tr;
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
fn prepare(
    slot: usize,
    pair: &Pair,
    root: &Path,
    stage: &Path,
    volume: u64,
) -> Result<Result<Swap, Outcome>> {
    let flags = pair.from_id.flags | pair.to_id.flags;
    // 嵌套在工作区里的另一个卷（例如放在内存盘上的缓存）既不能克隆，也不能交换。
    let elsewhere = pair.from_id.dev != volume || pair.to_id.dev != volume;
    if pair.to_id.nlink > 1 || flags & UNTOUCHABLE != 0 || elsewhere {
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

/// 文件自记录以来毫无变化时，返回它此刻的身份。改名会更新 ctime，因此比对的是内容：
/// 返回的身份必定对应比较过的内容，之后的任何修改都会让身份变化。
fn unchanged(path: &Path, id: &FileId, s: &Swap) -> Option<FileId> {
    let mut file = open_nofollow(path).ok()?;
    let now = FileId::of(&file).ok()?;
    let same = now.same_object(id)
        && now.same_except_ctime(id)
        && halves(content_digest(&mut file).ok()?) == s.content
        && halves(meta::digest(&file).ok()?) == s.attributes
        && FileId::of(&file).ok()? == now;
    same.then_some(now)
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
    let held = holders::in_use(&keys(batch.iter().map(|s| &s.old)), &HashSet::new());
    checkpoint::reach("compact.judging");

    // 第一轮：无人持有且毫无变化的旧文件可以删除，其余换回。
    let first = sched::map(Channel::Metadata, batch.iter().collect(), |s| {
        let (staged, path) = (stage.join(s.slot.to_string()), root.join(&s.rel));
        let now = match FileId::read(&staged) {
            Ok(now) => now,
            // 收尾时重复执行：这一个上次已经处理完。
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Some((Outcome::Busy, None)));
            }
            // 看不到不等于没有：它可能是唯一的一份内容，留到能读取时再判断。
            Err(e) => {
                return Err(e)
                    .with_context(|| tr!("无法读取 {}", "cannot read {}", staged.display()))
            }
        };
        if now.same_object(&s.clone) {
            // 没有换成，或者已经换回，留给第二轮判定替换品能否删除。
            return Ok(None);
        }
        if !held.contains(&s.old, &staged) && unchanged(&staged, &s.old, s).is_some() {
            remove_any(&staged)?;
            let outcome = if is_at(&path, &s.clone) {
                Outcome::Shared
            } else {
                Outcome::Busy
            };
            // 旧文件没有变化不代表换上去的也没有：调用方会据此更新 git 索引，必须单独核对。
            return Ok(Some((outcome, unchanged(&path, &s.clone, s))));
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
    let held = holders::in_use(&keys(returned.iter().map(|s| &s.clone)), &HashSet::new());
    let mut second = HashMap::new();
    let mut unsure = 0usize;
    for s in returned {
        let staged = stage.join(s.slot.to_string());
        let same = unchanged(&staged, &s.clone, s).is_some();
        let outcome = if same && !held.contains(&s.clone, &staged) {
            remove_any(&staged)?;
            Outcome::Busy
        } else {
            recovered::keep(repo, id, root, &s.rel, &staged)?;
            if same && !held.known(&s.clone) {
                // 没有查到谁打开过它，内容也与原文件相同，只是无法排除查不到的进程：
                // 保留下来，但这不是两个版本。
                unsure += 1;
                Outcome::Busy
            } else {
                Outcome::Conflict
            }
        };
        second.insert(s.slot, outcome);
    }
    if unsure > 0 {
        crate::ui::warn(&tr!(
            "有以其他用户身份运行的进程，无法确认 {unsure} 个文件的副本是否被它们打开，已保留；内容与原文件相同，可用 cowwt recover list 查看",
            "processes are running as another user, so {unsure} copies that they may have open were kept. They are identical to the original files; run cowwt recover list to see them"
        ));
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
    // 查不到的进程可能正打开着这些文件，换走之后它写入的内容就丢了，因此根本不去动。
    let strangers = holders::strangers();
    let volume = FileId::read(&stage)?.dev;
    let skipped = pairs
        .iter()
        .filter(|p| strangers.may_hold_file(&p.to_id, &root.join(&p.rel)))
        .count();
    if skipped > 0 {
        let pids: Vec<String> = strangers
            .near
            .iter()
            .map(|pid| format!("{pid} {}", holders::name(*pid)))
            .collect();
        crate::ui::warn(&if strangers.blind {
            tr!(
                "当前环境不允许查询其他进程（例如在沙箱里运行），无法确认这些文件是否正被别的程序打开，已跳过 {skipped} 个；换到不受限制的终端里运行，或在确认没有别的程序在用这些文件后设置 {}=1",
                "this environment does not allow looking at other processes (a sandbox, for example), so there is no telling whether another program has these files open, and {skipped} files were skipped. Run from an unrestricted terminal, or set {}=1 once you are sure no other program is using these files",
                holders::TRUST
            )
        } else if pids.is_empty() {
            tr!(
                "有其他用户的进程在运行，无法确认它们是否打开着别人也能写入的文件，已跳过 {skipped} 个",
                "processes of other users are running and may have files open that others can write to, so {skipped} files were skipped"
            )
        } else {
            tr!(
                "有以其他用户身份运行的进程（例如用 sudo 启动的，进程号 {}），无法确认它们是否打开着这里的文件，已跳过 {skipped} 个；等它们结束后再运行，或在确认它们不会碰这里的文件后设置 {}=1",
                "processes are running as another user (started with sudo, for example; PID {}), and they may have these files open, so {skipped} files were skipped. Run again after they exit, or set {}=1 once you are sure they do not touch these files",
                pids.join(", "),
                holders::TRUST
            )
        });
    }
    // 主要是读取与比较内容。
    let prepared = sched::map(Channel::Read, items, |(slot, pair)| {
        if strangers.may_hold_file(&pair.to_id, &root.join(&pair.rel)) {
            return Ok(Ok(Err(Outcome::Busy)));
        }
        let result = prepare(slot, pair, root, &stage, volume);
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
            Err(e) if crosses_volumes(&e) => Some(Outcome::Unsupported.into()),
            Err(e) => Some(Done::failed(&pair.rel, &e)),
        });
    }
    checkpoint::reach("compact.compared");
    // 已经被别的程序打开的文件不去交换：换走的那段时间里，按路径打开它的程序拿到的是
    // 替换品。交换之后的判定只用来兜住从这里到交换之间才打开的。
    let busy = holders::in_use(&keys(batch.iter().map(|s| &s.old)), &HashSet::new());
    let (batch, busy): (Vec<Swap>, Vec<Swap>) =
        batch.into_iter().partition(|s| !busy.known(&s.old));
    for s in &busy {
        remove_any(&stage.join(s.slot.to_string()))?;
        out[s.slot] = Some(Outcome::Busy.into());
    }
    checkpoint::reach("compact.checked");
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
                // 目录只读，或 ACL 禁止替换这个文件；也可能刚好挂上了另一个卷。
                Some(e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        || e.kind() == io::ErrorKind::CrossesDevices =>
                {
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

fn crosses_volumes(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::CrossesDevices)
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
    let dev = match FileId::read(stage) {
        Ok(id) => id.dev,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(e).with_context(|| tr!("无法读取 {}", "cannot read {}", stage.display()))
        }
    };
    let mut batch = batch.to_vec();
    for s in &mut batch {
        s.old.dev = dev;
        s.clone.dev = dev;
    }
    let done = settle(repo, id, root, stage, &batch)?;
    Ok(done.iter().filter(|(o, _)| *o == Outcome::Conflict).count())
}
