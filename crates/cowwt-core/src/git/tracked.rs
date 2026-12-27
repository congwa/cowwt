//! 索引与磁盘上被跟踪文件的对应关系：路径换算、身份记录、装入之后更新索引。

use super::index::Index;
use crate::fs::{bulk, open_nofollow, FileId, Kind, Stat};
use crate::sched::{self, Channel};
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 索引路径（字节）转本地路径片段。
#[cfg(unix)]
fn os_name(bytes: &[u8]) -> &OsStr {
    std::os::unix::ffi::OsStrExt::from_bytes(bytes)
}
#[cfg(windows)]
fn os_name(bytes: &[u8]) -> &OsStr {
    // git for Windows 的索引路径总是 UTF-8；非法路径不会与磁盘上的名字匹配，自然交给 git。
    OsStr::new(std::str::from_utf8(bytes).unwrap_or("\u{FFFD}"))
}

pub fn local_path(rel: &[u8]) -> PathBuf {
    rel.split(|&b| b == b'/').map(os_name).collect()
}

/// 索引还原出的目录结构。
#[derive(Default)]
pub(crate) struct Dir {
    pub files: HashMap<OsString, usize>,
    pub dirs: HashMap<OsString, Dir>,
}

impl Dir {
    pub fn build(index: &Index) -> Self {
        let mut root = Self::default();
        for (i, entry) in index.entries.iter().enumerate() {
            let mut parts = entry.path.split(|&b| b == b'/').map(os_name).peekable();
            let mut dir = &mut root;
            while let Some(name) = parts.next() {
                if parts.peek().is_none() {
                    dir.files.insert(name.to_owned(), i);
                } else {
                    dir = dir.dirs.entry(name.to_owned()).or_default();
                }
            }
        }
        root
    }

    pub fn find(&self, rel: &Path) -> Option<&Self> {
        rel.iter().try_fold(self, |dir, name| dir.dirs.get(name))
    }
}

/// 某一时刻各个被跟踪文件的完整身份，用来找出此后被改动的文件。
///
/// 只在索引自己看不出改动时才需要：写入后把 mtime 恢复原样，只有 ctime 会变，而 git 在 Windows
/// 上记的是创建时间，`core.trustctime` 为假时则完全不比较它。
#[derive(Default)]
pub struct Before {
    ids: Option<HashMap<PathBuf, FileId>>,
    /// 刚刚写入的文件的内容摘要：在时间戳前进之前再改动，身份可能看不出变化。
    recent: HashMap<PathBuf, u128>,
}

/// 时间戳的精度：HFS+ 按秒记录，FAT 是两秒；Linux 只在时钟中断时更新，最长约 10 毫秒。
fn is_recent(id: &FileId, now: SystemTime) -> bool {
    const SECOND: i64 = 1_000_000_000;
    let tick = if id.ctime % SECOND == 0 {
        2 * SECOND
    } else {
        SECOND / 50
    };
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(now.as_nanos()).is_ok_and(|now| now - id.ctime <= tick)
}

impl Before {
    /// `ignores_ctime` 是用户的配置。
    pub fn read(index: &Index, tree: &Path, ignores_ctime: bool) -> Result<Self> {
        if !cfg!(windows) && !ignores_ctime {
            return Ok(Self::default());
        }
        Ok(Self {
            ids: Some(Self::collect(index, tree)?),
            recent: HashMap::new(),
        })
    }

    /// 记下全部文件，此后的任何改动都能由 [`Self::holds`] 看出，不受时间戳精度影响。
    pub fn exact(index: &Index, tree: &Path) -> Result<Self> {
        let ids = Self::collect(index, tree)?;
        let now = SystemTime::now();
        let recent = ids.iter().filter(|(_, id)| is_recent(id, now));
        let recent = recent.map(|(rel, _)| rel.clone()).collect();
        let recent = sched::map(Channel::Read, recent, |rel: PathBuf| {
            let content = digest(&tree.join(&rel))?;
            Ok((rel, content))
        })?;
        Ok(Self {
            ids: Some(ids),
            recent: recent.into_iter().collect(),
        })
    }

    fn collect(index: &Index, tree: &Path) -> Result<HashMap<PathBuf, FileId>> {
        let dirs = Dir::build(index);
        let seed = vec![(PathBuf::new(), &dirs)];
        let found = sched::walk(Channel::Read, seed, |(rel, dir): (PathBuf, &Dir), more| {
            let mut out = Vec::new();
            for (name, id) in identities(&tree.join(&rel))? {
                if id.kind == Kind::Dir {
                    more.extend(dir.dirs.get(&name).map(|sub| (rel.join(&name), sub)));
                } else if dir.files.contains_key(&name) {
                    out.push((rel.join(&name), id));
                }
            }
            Ok(out)
        })?;
        Ok(found.into_iter().flatten().collect())
    }

    /// `tree` 中的 `rel` 刚刚写好，返回它的身份。
    pub fn note(&mut self, tree: &Path, rel: &Path) -> Result<FileId> {
        let path = tree.join(rel);
        let id = FileId::read(&path)?;
        self.recent.insert(rel.to_path_buf(), digest(&path)?);
        if let Some(ids) = &mut self.ids {
            ids.insert(rel.to_path_buf(), id);
        }
        Ok(id)
    }

    /// `root` 中的 `rel` 与记下的完全相同。只用于 [`Self::exact`]。
    pub fn holds(&self, root: &Path, rel: &Path, now: &FileId) -> bool {
        self.ids.as_ref().and_then(|ids| ids.get(rel)) == Some(now)
            && self
                .recent
                .get(rel)
                .is_none_or(|content| digest(&root.join(rel)).is_ok_and(|d| d == *content))
    }

    /// 索引写好之后再核对一次：作废在此期间又被改动的条目，返回是否需要重写索引。
    pub fn recheck(&self, index: &mut Index, root: &Path) -> Result<bool> {
        let Some(before) = &self.ids else {
            return Ok(false);
        };
        let now = Self::collect(index, root)?;
        let mut found = false;
        for i in 0..index.entries.len() {
            let rel = local_path(&index.entries[i].path);
            if before.get(&rel) != now.get(&rel) {
                index.invalidate(i);
                found = true;
            }
        }
        Ok(found)
    }

    /// 索引自己就能看出改动时总是返回 `true`。
    fn unchanged(&self, rel: &Path, now: &FileId) -> bool {
        self.ids
            .as_ref()
            .is_none_or(|ids| ids.get(rel) == Some(now))
    }
}

/// 内容装入 `root` 之后更新索引：改过名的文件登记新的状态，已被别人改动的条目作废，
/// 让 git 重新比较内容。`renamed` 是装入之前的身份与内容摘要。
///
/// `before` 随之更新为此刻核对过的身份。
pub fn reconcile(
    index: &mut Index,
    root: &Path,
    before: &mut Before,
    renamed: &HashMap<PathBuf, (FileId, u128)>,
) -> Result<()> {
    let tree = Dir::build(index);
    let seed = vec![(PathBuf::new(), &tree)];
    let updates = sched::walk(Channel::Read, seed, |(rel, dir): (PathBuf, &Dir), more| {
        let mut out = Vec::new();
        // 读不了的目录保持原有记录，git 自会检查。
        for (name, now) in identities(&root.join(&rel)).unwrap_or_default() {
            if now.kind == Kind::Dir {
                more.extend(dir.dirs.get(&name).map(|sub| (rel.join(&name), sub)));
                continue;
            }
            let Some(&i) = dir.files.get(&name) else {
                continue;
            };
            let entry = &index.entries[i];
            if !entry.is_plain(now.kind) {
                continue;
            }
            let rel = rel.join(&name);
            if entry.records(&Stat::from(&now)) && before.unchanged(&rel, &now) {
                continue;
            }
            let path = root.join(&rel);
            // 摘要前后身份都没变，登记的状态才对应核对过的内容。
            let same = renamed.get(&rel).is_some_and(|(before, content)| {
                entry.records(&Stat::from(before))
                    && before.same_object(&now)
                    && before.same_except_ctime(&now)
                    && digest(&path).is_ok_and(|d| d == *content)
                    && FileId::read(&path).is_ok_and(|again| again == now)
            });
            out.push((i, rel, now, same));
        }
        Ok(out)
    })?;
    for (i, rel, now, same) in updates.into_iter().flatten() {
        if same {
            index.adopt(i, &Stat::from(&now));
        } else {
            index.invalidate(i);
        }
        if let Some(before) = &mut before.ids {
            before.insert(rel, now);
        }
    }
    Ok(())
}

/// 目录里各个条目的身份；目录不存在时为空。
pub(crate) fn identities(dir: &Path) -> Result<HashMap<OsString, FileId>> {
    match bulk::read_dir(dir) {
        Ok(found) => Ok(found.into_iter().map(|f| (f.name, f.id)).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e.into()),
    }
}

/// 文件内容或链接目标的摘要。
pub fn digest(path: &Path) -> Result<u128> {
    use std::io::Read;
    if path.symlink_metadata()?.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        return Ok(xxhash_rust::xxh3::xxh3_128(
            target.as_os_str().as_encoded_bytes(),
        ));
    }
    let mut data = Vec::new();
    open_nofollow(path)?.read_to_end(&mut data)?;
    Ok(xxhash_rust::xxh3::xxh3_128(&data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn coarse_timestamps_stay_recent_for_longer() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut id = FileId::read(file.path()).unwrap();
        let at = |ms: u64| UNIX_EPOCH + Duration::from_millis(ms);
        id.ctime = 5_000_000_000;
        assert!(is_recent(&id, at(5_900)) && !is_recent(&id, at(7_001)));
        id.ctime = 5_000_000_001;
        assert!(is_recent(&id, at(5_010)) && !is_recent(&id, at(5_100)));
        // 时间来自别处、比本机快。
        assert!(is_recent(&id, at(4_000)));
    }

    #[test]
    fn exact_records_notice_edits_the_timestamps_miss() {
        let dir = tempfile::tempdir().unwrap();
        let (path, rel) = (dir.path().join("f"), Path::new("f"));
        std::fs::write(&path, "aaa").unwrap();
        let mut before = Before {
            ids: Some(HashMap::new()),
            ..Before::default()
        };
        let id = before.note(dir.path(), rel).unwrap();
        assert!(before.holds(dir.path(), rel, &id));
        std::fs::write(&path, "bbb").unwrap();
        // 假定身份看不出变化。
        assert!(!before.holds(dir.path(), rel, &id));
    }
}
