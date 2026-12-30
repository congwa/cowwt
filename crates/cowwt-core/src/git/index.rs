//! git 索引的最小读写。
//!
//! 只做一件事：把已知内容正确的条目改成新文件的 stat，让 git 不必重新计算哈希。
//! 用于新工作区时只保留缓存树扩展；用于已有工作区时在原字节上就地改写，扩展全部保留。
//! 支持 v2 / v3 / v4 以及 SHA-1 / SHA-256。拆分索引与稀疏目录索引不在此处理，
//! 由调用方先让 git 转换成完整索引。

use crate::fs::{Kind, Stat};
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use sha1::Digest;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SIGNATURE: &[u8; 4] = b"DIRC";
const HEADER_LEN: usize = 12;
/// 对象 ID 之前的定长 stat 区域。
const STAT_LEN: usize = 40;
const FLAG_ASSUME_VALID: u16 = 0x8000;
const FLAG_EXTENDED: u16 = 0x4000;
const STAGE_MASK: u16 = 0x3000;
const EXT_SKIP_WORKTREE: u16 = 0x4000;
const EXT_INTENT_TO_ADD: u16 = 0x2000;
const MODE_TYPE_MASK: u32 = 0o170_000;
const MODE_REGULAR: u32 = 0o100_000;
const MODE_SYMLINK: u32 = 0o120_000;
const MODE_SUBMODULE: u32 = 0o160_000;
const MODE_EXEC_BIT: u32 = 0o100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashKind {
    Sha1,
    Sha256,
}

impl HashKind {
    /// 对象 ID：对“类型 长度\0内容”求摘要。
    pub fn object_id(self, kind: &str, content: &[u8]) -> Vec<u8> {
        let mut data = format!("{kind} {}\0", content.len()).into_bytes();
        data.extend_from_slice(content);
        self.digest(&data)
    }

    fn len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => sha1::Sha1::digest(data).to_vec(),
            Self::Sha256 => sha2::Sha256::digest(data).to_vec(),
        }
    }
}

#[derive(Debug)]
pub struct Entry {
    offset: usize,
    /// 以 `/` 分隔的仓库相对路径。
    pub path: Vec<u8>,
    ctime: (u32, u32),
    mtime: (u32, u32),
    ino: u32,
    mode: u32,
    size: u32,
    /// 普通的已合并条目：没有冲突，也没有 assume-unchanged、skip-worktree 等标记。
    plain: bool,
    is_skipped: bool,
}

impl Entry {
    pub fn is_regular(&self) -> bool {
        self.mode & MODE_TYPE_MASK == MODE_REGULAR
    }

    /// 稀疏检出没有把它写到磁盘上。
    pub fn is_skipped(&self) -> bool {
        self.is_skipped
    }

    pub fn is_submodule(&self) -> bool {
        self.mode & MODE_TYPE_MASK == MODE_SUBMODULE
    }

    /// 能否相信磁盘文件内容就是该条目记录的对象。
    ///
    /// 与 git 的判断一致，并额外要求 mtime 早于索引写入时间，排除“同一时刻被改动”的可能。
    pub fn matches(&self, st: &Stat, index_mtime: (u32, u32)) -> bool {
        self.mtime < index_mtime && self.records(st)
    }

    /// 记录的正是这个文件此刻的状态。
    pub fn records(&self, st: &Stat) -> bool {
        let same_time = |a: (u32, u32), b: (u32, u32)| {
            // 部分 git 构建不记录纳秒。
            a.0 == b.0 && (a.1 == b.1 || a.1 == 0)
        };
        self.plain
            && self.kind_matches(st.kind)
            && self.size == st.size
            && same_time(self.mtime, st.mtime)
            && same_time(self.ctime, st.ctime)
            && (self.ino == 0 || self.ino == st.ino)
    }

    /// 普通的已合并条目，且磁盘上的类型与记录一致。
    pub fn is_plain(&self, kind: Kind) -> bool {
        self.plain && self.kind_matches(kind)
    }

    fn kind_matches(&self, kind: Kind) -> bool {
        match kind {
            Kind::File { executable } => {
                self.is_regular()
                    && (cfg!(windows) || executable == (self.mode & MODE_EXEC_BIT != 0))
            }
            Kind::Symlink => self.mode & MODE_TYPE_MASK == MODE_SYMLINK,
            Kind::Dir | Kind::Other => false,
        }
    }
}

#[derive(Debug)]
pub struct Index {
    data: Vec<u8>,
    hash: HashKind,
    entries_end: usize,
    /// 缓存树扩展：保留它可以加快后续 git 命令；其余扩展与具体工作区绑定，一律丢弃。
    tree_ext: Option<Range<usize>>,
    pub entries: Vec<Entry>,
}

fn be32(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data
        .get(at..at + 4)
        .with_context(|| pick("索引文件不完整", "the index file is truncated"))?;
    Ok(u32::from_be_bytes(bytes.try_into()?))
}

fn be16(data: &[u8], at: usize) -> Result<u16> {
    let bytes = data
        .get(at..at + 2)
        .with_context(|| pick("索引文件不完整", "the index file is truncated"))?;
    Ok(u16::from_be_bytes(bytes.try_into()?))
}

/// v4 使用的变长整数，返回值与占用字节数。
fn varint(data: &[u8]) -> Result<(usize, usize)> {
    let mut value = 0usize;
    for (i, byte) in data.iter().enumerate() {
        value = value
            .checked_shl(7)
            .and_then(|v| v.checked_add((byte & 0x7F) as usize))
            .with_context(|| pick("索引变长整数溢出", "integer overflow in the index file"))?;
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
        value += 1;
    }
    bail!(pick(
        "索引变长整数不完整",
        "truncated integer in the index file"
    ))
}

impl Index {
    /// 解析索引。需要 git 先行转换的格式会返回错误。
    pub fn parse(data: Vec<u8>, hash: HashKind) -> Result<Self> {
        ensure!(
            data.get(..4) == Some(SIGNATURE),
            pick("不是 git 索引文件", "not a git index file")
        );
        let version = be32(&data, 4)?;
        ensure!(
            (2..=4).contains(&version),
            tr!(
                "不支持的索引版本 {version}",
                "unsupported index version {version}"
            )
        );
        let count = be32(&data, 8)? as usize;
        let body_end = data
            .len()
            .checked_sub(hash.len())
            .with_context(|| pick("索引文件不完整", "the index file is truncated"))?;

        let mut entries = Vec::with_capacity(count.min(data.len() / STAT_LEN));
        let mut at = HEADER_LEN;
        let mut prev: Vec<u8> = Vec::new();
        for _ in 0..count {
            let start = at;
            let flags_at = start + STAT_LEN + hash.len();
            let flags = be16(&data, flags_at)?;
            let mut plain = flags & (FLAG_ASSUME_VALID | STAGE_MASK) == 0;
            let mut is_skipped = false;
            let mut name_at = flags_at + 2;
            if flags & FLAG_EXTENDED != 0 {
                let ext = be16(&data, name_at)?;
                plain &= ext & (EXT_SKIP_WORKTREE | EXT_INTENT_TO_ADD) == 0;
                is_skipped = ext & EXT_SKIP_WORKTREE != 0;
                name_at += 2;
            }
            let mut path = Vec::new();
            if version == 4 {
                let (strip, used) = varint(
                    data.get(name_at..body_end)
                        .with_context(|| pick("索引文件不完整", "the index file is truncated"))?,
                )?;
                let keep = prev.len().checked_sub(strip).with_context(|| {
                    pick(
                        "索引路径压缩有误",
                        "invalid path compression in the index file",
                    )
                })?;
                path.extend_from_slice(&prev[..keep]);
                name_at += used;
            }
            let rest = data
                .get(name_at..body_end)
                .with_context(|| pick("索引文件不完整", "the index file is truncated"))?;
            let len = rest
                .iter()
                .position(|&b| b == 0)
                .with_context(|| pick("索引路径没有结尾", "unterminated path in the index file"))?;
            path.extend_from_slice(&rest[..len]);
            let name_end = name_at + len;
            // v2/v3 用 1 到 8 个 NUL 把条目补齐到 8 的倍数；v4 只有一个结尾 NUL。
            at = if version == 4 {
                name_end + 1
            } else {
                start + ((name_end - start + 8) & !7)
            };
            ensure!(
                at <= body_end,
                pick("索引文件不完整", "the index file is truncated")
            );
            prev.clone_from(&path);
            entries.push(Entry {
                offset: start,
                path,
                ctime: (be32(&data, start)?, be32(&data, start + 4)?),
                mtime: (be32(&data, start + 8)?, be32(&data, start + 12)?),
                ino: be32(&data, start + 20)?,
                mode: be32(&data, start + 24)?,
                size: be32(&data, start + 36)?,
                plain,
                is_skipped,
            });
        }

        let entries_end = at;
        let mut tree_ext = None;
        while at + 8 <= body_end {
            let sig = &data[at..at + 4];
            let end = at + 8 + be32(&data, at + 4)? as usize;
            ensure!(
                end <= body_end,
                pick("索引扩展不完整", "truncated extension in the index file")
            );
            match sig {
                b"TREE" => tree_ext = Some(at..end),
                // 可选扩展以大写字母开头，其余必须理解才能使用该索引。
                _ if sig[0].is_ascii_uppercase() => {}
                _ => bail!(tr!(
                    "索引使用了扩展 {}",
                    "the index file uses the extension {}",
                    String::from_utf8_lossy(sig)
                )),
            }
            at = end;
        }
        Ok(Self {
            data,
            hash,
            entries_end,
            tree_ext,
            entries,
        })
    }

    /// 条目记录的对象 ID。
    pub fn oid(&self, i: usize) -> &[u8] {
        let at = self.entries[i].offset + STAT_LEN;
        &self.data[at..at + self.hash.len()]
    }

    /// 读入时的完整内容。
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// 条目已就位：写入新文件的 stat。
    pub fn adopt(&mut self, i: usize, st: &Stat) {
        let at = self.entries[i].offset;
        for (slot, value) in [
            st.ctime.0, st.ctime.1, st.mtime.0, st.mtime.1, st.dev, st.ino,
        ]
        .into_iter()
        .enumerate()
        {
            self.put(at + slot * 4, value);
        }
        self.put(at + 28, st.uid);
        self.put(at + 32, st.gid);
        self.put(at + 36, st.size);
        let entry = &mut self.entries[i];
        (entry.ctime, entry.mtime) = (st.ctime, st.mtime);
        (entry.ino, entry.size) = (st.ino, st.size);
    }

    /// 条目未就位：清空 stat 并去掉“不必检查”的标记，迫使 git 重新检出。
    pub fn invalidate(&mut self, i: usize) {
        let at = self.entries[i].offset;
        for slot in [0, 4, 8, 12, 16, 20, 28, 32, 36] {
            self.put(at + slot, 0);
        }
        let entry = &mut self.entries[i];
        (entry.ctime, entry.mtime) = ((0, 0), (0, 0));
        (entry.ino, entry.size) = (0, 0);
        let flags_at = at + STAT_LEN + self.hash.len();
        self.data[flags_at] &= !((FLAG_ASSUME_VALID >> 8) as u8);
        if self.data[flags_at] & (FLAG_EXTENDED >> 8) as u8 != 0 {
            self.data[flags_at + 2] &= !((EXT_SKIP_WORKTREE >> 8) as u8);
        }
    }

    /// 就地改写后的完整文件内容：保留全部扩展，只重算结尾的校验和。
    pub fn patched(&self) -> Vec<u8> {
        let mut out = self.data.clone();
        let body = out.len() - self.hash.len();
        // `index.skipHash` 会把校验和写成全零，保持原样。
        if out[body..].iter().any(|&b| b != 0) {
            let digest = self.hash.digest(&out[..body]);
            out[body..].copy_from_slice(&digest);
        }
        out
    }

    fn put(&mut self, at: usize, value: u32) {
        self.data[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }

    /// 序列化为可直接写盘的索引文件。
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len());
        out.extend_from_slice(&self.data[..self.entries_end]);
        if let Some(range) = &self.tree_ext {
            out.extend_from_slice(&self.data[range.clone()]);
        }
        let digest = self.hash.digest(&out);
        out.extend_from_slice(&digest);
        out
    }
}

/// 按 git 的约定写入索引：独占创建 `<索引>.lock`，写完后改名。锁已存在时返回错误。
///
/// `mtime` 用于保留旧索引的写入时间：git 靠它判断哪些条目可能在写入索引的同一时刻
/// 又被改动，改动它会让这些条目被误认为没有问题。
#[allow(clippy::disallowed_methods)]
pub fn replace_locked(
    index: &Path,
    make: impl FnOnce() -> Result<Option<Vec<u8>>>,
    mtime: Option<SystemTime>,
) -> Result<bool> {
    let mut name = index.as_os_str().to_owned();
    name.push(".lock");
    let lock = PathBuf::from(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .with_context(|| {
            pick(
                "索引正在被其他 git 进程使用",
                "the index is in use by another git process",
            )
        })?;
    let result = (|| -> Result<bool> {
        // 持锁之后才读取旧索引，否则可能覆盖别人刚写入的内容。
        let Some(data) = make()? else {
            return Ok(false);
        };
        file.write_all(&data)?;
        if let Ok(meta) = index.metadata() {
            file.set_permissions(meta.permissions())?;
        }
        if let Some(t) = mtime {
            file.set_modified(t)?;
        }
        drop(file);
        std::fs::rename(&lock, index)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&lock);
    }
    result
}

pub fn write_locked(index: &Path, data: &[u8]) -> Result<()> {
    replace_locked(index, || Ok(Some(data.to_vec())), None).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_matches_git_encoding() {
        assert_eq!(varint(&[0x05]).unwrap(), (5, 1));
        assert_eq!(varint(&[0x80, 0x00]).unwrap(), (128, 2));
        assert!(varint(&[0x80]).is_err());
    }

    #[test]
    fn patching_keeps_extensions_and_a_skipped_checksum() {
        let mut data = b"DIRC\0\0\0\x02\0\0\0\x01".to_vec();
        data.extend([0; 24]);
        data.extend(MODE_REGULAR.to_be_bytes());
        data.extend([0; 12]);
        data.extend([7; 20]);
        data.extend(1u16.to_be_bytes());
        data.extend(b"a\0");
        data.extend(b"UNTR\0\0\0\x02xy");
        let body = data.len();
        for skip_hash in [false, true] {
            let mut file = data.clone();
            file.extend(if skip_hash { [0; 20] } else { [1; 20] });
            let mut index = Index::parse(file, HashKind::Sha1).unwrap();
            assert_eq!(index.entries[0].path, b"a");
            let st = Stat {
                ctime: (1, 2),
                mtime: (3, 4),
                dev: 5,
                ino: 6,
                uid: 7,
                gid: 8,
                size: 9,
                kind: Kind::File { executable: false },
            };
            index.adopt(0, &st);
            let out = index.patched();
            assert_eq!(&out[body - 10..body], &data[body - 10..]);
            assert_eq!(out[body..].iter().all(|&b| b == 0), skip_hash);
            let back = Index::parse(out, HashKind::Sha1).unwrap();
            assert!(back.entries[0].matches(&st, (10, 0)));
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(Index::parse(b"nope".to_vec(), HashKind::Sha1).is_err());
        let mut truncated = b"DIRC\0\0\0\x02\0\0\0\x05".to_vec();
        truncated.extend([0; 20]);
        assert!(Index::parse(truncated, HashKind::Sha1).is_err());
    }
}
