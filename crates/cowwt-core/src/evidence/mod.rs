//! 内容可信证据：决定源里的哪些文件可以直接克隆并写进新工作区的索引。
//!
//! 元数据只能证明“自上次核对后没有变过”，不能证明内容正确，因此每个文件的每种状态
//! 都至少读取并核对过一次内容。核对结果按“路径、对象、文件身份”记录，
//! 任何一项变化都会让旧记录自然失效。

mod attributes;
mod rules;
pub mod store;
mod verify;

pub use attributes::{hex, is_attributes_file, Workspace};
pub use rules::{is_custom_filter, Class, Rules, ATTRIBUTES};
pub use verify::{check, Item, Verdict};

use crate::fs::{unique_sibling, FileId};
use anyhow::Result;
use std::path::Path;
use store::Record;
use xxhash_rust::xxh3::Xxh3;

/// 某个文件的某种状态对应某个对象，这一事实的编号。
fn key(path: &[u8], oid: &[u8], id: &FileId) -> u64 {
    let mut h = Xxh3::new();
    h.update(&(path.len() as u64).to_le_bytes());
    h.update(path);
    h.update(oid);
    id.hash_into(&mut h);
    h.digest()
}

/// 文件系统此刻的时钟。它的精度可能低于系统时钟，必须用真实文件读取。
#[allow(clippy::disallowed_methods)]
pub fn filesystem_clock(dir: &Path) -> Result<i64> {
    std::fs::create_dir_all(dir)?;
    let probe = unique_sibling(&dir.join("clock"));
    std::fs::write(&probe, b"")?;
    let id = FileId::read(&probe);
    let _ = std::fs::remove_file(&probe);
    Ok(id?.mtime)
}

/// 逐项判断 `root` 中的文件是否等于对应对象在当前规则下的检出结果。
///
/// 已有记录的直接采信，其余现场核对并补上记录。
pub fn vouch(
    state_dir: &Path,
    root: &Path,
    rules: &Rules,
    workspace: &Workspace,
    items: Vec<Item>,
) -> Result<Vec<bool>> {
    let old = Record::load(state_dir, root, store::DONOR, rules.digest()).unwrap_or_default();
    let mut ok = vec![false; items.len()];
    let mut new = Record::default();
    let mut unknown = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let key = key(&item.path, &item.oid, &item.id);
        if old.yes(key) {
            ok[i] = true;
            new.add(key, true);
        } else if old.no(key) {
            new.add(key, false);
        } else {
            unknown.push((i, key, item));
        }
    }
    if unknown.is_empty() {
        return Ok(ok);
    }
    // 核对开始之后的修改，ctime 都不会早于这个时刻；同一时刻的不作记录，下次重新核对。
    let since = filesystem_clock(state_dir)?;
    let (places, items): (Vec<_>, Vec<_>) = unknown
        .into_iter()
        .map(|(i, key, item)| ((i, key, item.id.ctime), item))
        .unzip();
    let verdicts = check(root, rules, workspace, items)?;
    for ((i, key, ctime), verdict) in places.into_iter().zip(verdicts) {
        ok[i] = verdict == Verdict::Same;
        if ctime < since && verdict != Verdict::Unstable {
            new.add(key, ok[i]);
        }
    }
    // 记录只影响下次的速度，写不进去不算失败。
    if let Err(e) = new.save(state_dir, root, store::DONOR, rules.digest()) {
        crate::ui::detail(&format!("{e:#}"));
    }
    Ok(ok)
}
