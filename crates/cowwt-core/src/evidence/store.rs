//! 证据记录的存取：`.git/cowwt/evidence/`。
//!
//! 损坏、版本不符或规则已变的记录一律视为不存在，代价只是重新核对一次。
#![allow(clippy::disallowed_methods)]

use crate::fs::write_atomic;
use anyhow::Result;
use std::path::{Path, PathBuf};
use xxhash_rust::xxh3::{xxh3_128, xxh3_64};

/// 克隆源：内容是否等于索引记录的对象。
pub const DONOR: &str = "donor";
/// 去重：两个文件是否已经共享，或比较过并且不同。
pub const PAIRS: &str = "pairs";

const MAGIC: &[u8; 16] = b"cowwt-evidence-1";
const DIGEST: usize = 16;

/// 两组互斥的事实编号。
#[derive(Debug, Default)]
pub struct Record {
    yes: Vec<u64>,
    no: Vec<u64>,
}

impl Record {
    /// 只对读取得到的记录有效，它们是有序的。
    pub fn yes(&self, key: u64) -> bool {
        self.yes.binary_search(&key).is_ok()
    }

    pub fn no(&self, key: u64) -> bool {
        self.no.binary_search(&key).is_ok()
    }

    pub fn add(&mut self, key: u64, yes: bool) {
        if yes {
            self.yes.push(key);
        } else {
            self.no.push(key);
        }
    }

    pub fn load(state_dir: &Path, root: &Path, kind: &str, rules: u128) -> Option<Self> {
        let bytes = std::fs::read(file(state_dir, root, kind)).ok()?;
        let (saved_root, saved_rules, me) = decode(&bytes)?;
        (saved_root == root.as_os_str().as_encoded_bytes() && saved_rules == rules).then_some(me)
    }

    pub fn save(mut self, state_dir: &Path, root: &Path, kind: &str, rules: u128) -> Result<()> {
        let root_bytes = root.as_os_str().as_encoded_bytes();
        let mut out = MAGIC.to_vec();
        out.extend(rules.to_le_bytes());
        out.extend((root_bytes.len() as u64).to_le_bytes());
        out.extend(root_bytes);
        for list in [&mut self.yes, &mut self.no] {
            list.sort_unstable();
            list.dedup();
            out.extend((list.len() as u64).to_le_bytes());
            out.extend(list.iter().flat_map(|k| k.to_le_bytes()));
        }
        out.extend(xxh3_128(&out).to_le_bytes());
        write_atomic(&file(state_dir, root, kind), &out)?;
        Ok(())
    }
}

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("evidence")
}

fn file(state_dir: &Path, root: &Path, kind: &str) -> PathBuf {
    let name = xxh3_64(root.as_os_str().as_encoded_bytes());
    dir(state_dir).join(format!("{name:016x}.{kind}"))
}

fn decode(bytes: &[u8]) -> Option<(&[u8], u128, Record)> {
    let (body, digest) = bytes.split_at_checked(bytes.len().checked_sub(DIGEST)?)?;
    if xxh3_128(body).to_le_bytes() != digest {
        return None;
    }
    let mut rest = body.strip_prefix(MAGIC)?;
    let mut take = |n: usize| -> Option<&[u8]> {
        let (head, tail) = rest.split_at_checked(n)?;
        rest = tail;
        Some(head)
    };
    let rules = u128::from_le_bytes(take(16)?.try_into().ok()?);
    let len = u64::from_le_bytes(take(8)?.try_into().ok()?) as usize;
    let root = take(len)?;
    let mut lists = [Vec::new(), Vec::new()];
    for list in &mut lists {
        let n = u64::from_le_bytes(take(8)?.try_into().ok()?) as usize;
        *list = take(n.checked_mul(8)?)?
            .as_chunks()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
    }
    let [yes, no] = lists;
    Some((root, rules, Record { yes, no }))
}

/// 删除所属目录已经不存在的记录。
pub fn sweep(state_dir: &Path) {
    for entry in std::fs::read_dir(dir(state_dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let alive = decode(&bytes).is_some_and(|(root, ..)| {
            std::str::from_utf8(root).map_or(true, |r| Path::new(r).exists())
        });
        if !alive {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_round_trip_and_rejects_damage() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("root"));
        let mut r = Record::default();
        for k in [9, 3, u64::MAX, 3] {
            r.add(k, true);
        }
        r.add(5, false);
        r.save(&state, &root, DONOR, 7).unwrap();
        let back = Record::load(&state, &root, DONOR, 7).unwrap();
        assert!(back.yes(3) && back.yes(9) && back.yes(u64::MAX) && back.no(5));
        assert!(!back.yes(5) && !back.no(3));
        assert!(Record::load(&state, &root, DONOR, 8).is_none(), "规则已变");
        assert!(Record::load(&state, &root, PAIRS, 7).is_none());

        let path = file(&state, &root, DONOR);
        let mut bytes = std::fs::read(&path).unwrap();
        for at in [0, 20, bytes.len() / 2, bytes.len() - 1] {
            bytes[at] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            assert!(Record::load(&state, &root, DONOR, 7).is_none(), "{at}");
            bytes[at] ^= 1;
        }
        std::fs::write(&path, &bytes[..bytes.len() - 9]).unwrap();
        assert!(Record::load(&state, &root, DONOR, 7).is_none());
        sweep(&state);
        assert!(!path.exists());
    }
}
