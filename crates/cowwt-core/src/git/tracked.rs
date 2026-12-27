//! 被跟踪源码的克隆：只取源中有内容证据的文件，其余交给 git 检出。

use super::cmd::Git;
use super::donor::Donor;
use super::index::{HashKind, Index};
use crate::checkpoint;
use crate::evidence::{self, Item, Rules, Verdict, Workspace};
use crate::fs::{
    bulk, clone_file, open_nofollow, parents, set_mtime, unique_sibling, FileId, Kind, Parents,
    Stat,
};
use crate::sched::{self, Channel};
use crate::txn::discard_staged;
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

/// 内容会影响其他文件检出结果的文件。
const RULE_FILES: [&str; 2] = [".gitattributes", ".lfsconfig"];
/// 文件系统通常不区分文件名的大小写与 Unicode 规范化形式的平台。
const RENAMES: bool = cfg!(target_os = "macos");

/// 只有支持目录级克隆的平台才值得把整目录合并成一次操作。
const MERGE_DIRS: bool = cfg!(target_os = "macos");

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
struct Dir {
    files: HashMap<OsString, usize>,
    dirs: HashMap<OsString, Dir>,
}

impl Dir {
    fn build(index: &Index) -> Self {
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

    fn find(&self, rel: &Path) -> Option<&Self> {
        rel.iter().try_fold(self, |dir, name| dir.dirs.get(name))
    }
}

/// 源目录中不受跟踪的条目。
#[derive(Debug, Clone)]
pub struct Unknown {
    pub rel: PathBuf,
    pub is_dir: bool,
}

/// 磁盘上存在、类型与索引一致的被跟踪文件或链接。
struct Present {
    /// 在索引中的序号。
    entry: usize,
    name: OsString,
    id: FileId,
    stream: Option<u64>,
}

/// 一个目录的扫描结果，不含下级目录的内容。
struct Folder {
    rel: PathBuf,
    present: Vec<Present>,
    /// 磁盘上恰好是索引记录的那些条目，没有多余也没有缺少。
    exact: bool,
    /// 目录本身带有锁定标志：整个克隆会把标志带过去。
    locked: bool,
    /// 有条目在磁盘上的名字与索引里的写法不同（大小写或 Unicode 规范化形式），
    /// 这里一律用索引里的名字。
    renamed: bool,
    unknown: Vec<Unknown>,
    /// 这个目录读不了的原因；其中的内容不在清单里。
    unreadable: Option<String>,
}

/// 一次源扫描的结果。
pub struct DonorScan {
    index: Index,
    index_mtime: (u32, u32),
    tree: Dir,
    /// 父目录在前。
    folders: Vec<Folder>,
    unknown: Vec<Unknown>,
    /// 目标提交中 [`RULE_FILES`] 与源索引不同的目录，其下文件的检出结果可能不同。
    tainted: Vec<PathBuf>,
    /// 读不了的目录与原因，只在 [`scan_readable`] 的结果里出现。
    unreadable: Vec<(PathBuf, String)>,
}

/// 可用于去重的被跟踪文件。
pub struct Candidate<'a> {
    pub rel: PathBuf,
    pub oid: &'a [u8],
    pub id: FileId,
    pub stream: Option<u64>,
}

impl DonorScan {
    pub fn unknown(&self) -> &[Unknown] {
        &self.unknown
    }

    /// 读不了、因而没有列出内容的目录与原因。
    pub fn unreadable(&self) -> &[(PathBuf, String)] {
        &self.unreadable
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// 源索引中的条目总数。
    pub fn total(&self) -> usize {
        self.index.entries.len()
    }

    fn present(&self) -> impl Iterator<Item = (&Folder, &Present)> {
        self.folders
            .iter()
            .flat_map(|f| f.present.iter().map(move |p| (f, p)))
    }

    /// 磁盘上的普通文件与索引记录的对象 ID。内容可能已被改动，调用方必须自行比较。
    pub fn candidates(&self) -> impl Iterator<Item = Candidate<'_>> {
        self.present()
            .filter(|(_, p)| p.id.is_file())
            .map(|(f, p)| Candidate {
                rel: f.rel.join(&p.name),
                oid: self.index.oid(p.entry),
                id: p.id,
                stream: p.stream,
            })
    }

    /// 索引认为没有改动的文件，以及用于核对内容的信息。
    pub fn believed_clean(&self) -> Vec<Item> {
        self.present()
            .filter(|(_, p)| {
                self.index.entries[p.entry].matches(&Stat::from(&p.id), self.index_mtime)
            })
            .map(|(_, p)| self.item(p, p.id))
            .collect()
    }

    fn item(&self, p: &Present, id: FileId) -> Item {
        Item {
            path: self.index.entries[p.entry].path.clone(),
            oid: self.index.oid(p.entry).to_vec(),
            id,
        }
    }

    fn is_tainted(&self, rel: &Path) -> bool {
        self.tainted.iter().any(|t| rel.starts_with(t))
    }
}

/// 扫描源目录。`target` 是即将检出的提交；只列出文件、不打算克隆源码时不需要。
/// 有目录读不了时整个失败：调用方要的是完整的清单。
pub fn scan(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    target: Option<&str>,
    scratch: &Path,
) -> Result<DonorScan> {
    scan_with(git, donor, hash, target, scratch, false)
}

/// 同 [`scan`]，但读不了的目录只记入 [`DonorScan::unreadable`]，其余照常列出：
/// 那里的文件不会被采用，由 git 写出。
pub fn scan_readable(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    target: Option<&str>,
    scratch: &Path,
) -> Result<DonorScan> {
    scan_with(git, donor, hash, target, scratch, true)
}

fn scan_with(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    target: Option<&str>,
    scratch: &Path,
    lenient: bool,
) -> Result<DonorScan> {
    // 先取时间再读内容：期间索引若被改写，只会让判断更保守。
    let mtime = Stat::read(&donor.index)
        .with_context(|| pick("无法读取源索引", "cannot read the source index"))?
        .mtime;
    let index = read_index(git, donor, hash, scratch)?;
    let comparing = target
        .map(|commit| Comparing::start(git, donor, &index, commit, scratch))
        .transpose()?;
    let mut scan = survey(donor, index, mtime, lenient)?;
    if let Some(comparing) = comparing {
        scan.tainted = comparing.tainted()?;
    }
    Ok(scan)
}

/// 读取源的索引。拆分索引与稀疏目录索引让 git 在临时副本上转换，不改动源的索引。
pub fn read_index(git: &Git, donor: &Donor, hash: HashKind, scratch: &Path) -> Result<Index> {
    std::fs::read(&donor.index)
        .with_context(|| pick("无法读取源索引", "cannot read the source index"))
        .and_then(|bytes| Index::parse(bytes, hash))
        .or_else(|_| converted(git, donor, hash, scratch))
}

/// 比较源索引与目标提交，与目录扫描同时进行。
///
/// 只比较两个提交不够：源可能暂存了还没有提交的属性文件，它的磁盘内容是按那份规则检出的。
struct Comparing {
    child: std::process::Child,
    /// 索引的私有副本，保证比较的正是之后使用的那一份。
    copy: PathBuf,
}

impl Comparing {
    #[allow(clippy::disallowed_methods)]
    fn start(
        git: &Git,
        donor: &Donor,
        index: &Index,
        commit: &str,
        scratch: &Path,
    ) -> Result<Self> {
        std::fs::create_dir_all(scratch)?;
        let copy = unique_sibling(&scratch.join("index"));
        let child = std::fs::write(&copy, index.bytes()).and_then(|()| {
            donor
                .git(git, &copy)
                .args(["-c", "core.fsmonitor=false", "diff-index", "--cached"])
                .args(["--name-only", "--no-renames", "-z", commit, "--"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        });
        match child {
            Ok(child) => Ok(Self { child, copy }),
            Err(e) => {
                let _ = std::fs::remove_file(&copy);
                Err(e.into())
            }
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn tainted(self) -> Result<Vec<PathBuf>> {
        let out = self.child.wait_with_output();
        let _ = std::fs::remove_file(&self.copy);
        let out = out?;
        anyhow::ensure!(out.status.success(), "git diff-index failed");
        Ok(out
            .stdout
            .split(|&b| b == 0)
            .map(local_path)
            .filter(|p| {
                RULE_FILES
                    .iter()
                    .any(|n| p.file_name() == Some(OsStr::new(n)))
            })
            .map(|p| p.parent().unwrap_or(Path::new("")).to_path_buf())
            .collect())
    }
}

#[allow(clippy::disallowed_methods)]
fn converted(git: &Git, donor: &Donor, hash: HashKind, scratch: &Path) -> Result<Index> {
    std::fs::create_dir_all(scratch)?;
    let tmp = unique_sibling(&scratch.join("index"));
    let result = (|| {
        std::fs::copy(&donor.index, &tmp)?;
        let mut cmd = donor.git(git, &tmp);
        for item in [
            "core.splitIndex=false",
            "index.sparse=false",
            "core.fsmonitor=false",
            "core.untrackedCache=false",
        ] {
            cmd.args(["-c", item]);
        }
        cmd.args(["update-index", "-q", "--no-split-index", "--really-refresh"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // 有文件被修改时退出码非零，属于正常情况。
        cmd.status()?;
        Index::parse(std::fs::read(&tmp)?, hash)
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

fn survey(
    donor: &Donor,
    index: Index,
    index_mtime: (u32, u32),
    lenient: bool,
) -> Result<DonorScan> {
    let tree = Dir::build(&index);
    let seed = vec![(PathBuf::new(), &tree, false)];
    let mut folders = sched::walk(Channel::Read, seed, |(rel, dir, locked), more| {
        let (folder, below) = visit(&donor.root, &index, dir, rel, locked, lenient)?;
        more.extend(below);
        Ok(folder)
    })?;
    // 按字节排序时，父目录是子目录的前缀，总在前面。
    folders.sort_unstable_by(|a, b| a.rel.as_os_str().cmp(b.rel.as_os_str()));
    let unknown = folders
        .iter_mut()
        .flat_map(|f| std::mem::take(&mut f.unknown))
        .collect();
    let unreadable = folders
        .iter_mut()
        .filter_map(|f| Some((f.rel.clone(), f.unreadable.take()?)))
        .collect();
    Ok(DonorScan {
        index,
        index_mtime,
        tree,
        folders,
        unknown,
        tainted: Vec::new(),
        unreadable,
    })
}

type Below<'a> = Vec<(PathBuf, &'a Dir, bool)>;

fn visit<'a>(
    root: &Path,
    index: &Index,
    dir: &'a Dir,
    rel: PathBuf,
    locked: bool,
    lenient: bool,
) -> Result<(Folder, Below<'a>)> {
    let mut below = Vec::new();
    let mut out = Folder {
        rel,
        present: Vec::new(),
        exact: true,
        locked,
        renamed: false,
        unknown: Vec::new(),
        unreadable: None,
    };
    let at = root.join(&out.rel);
    let found = match bulk::read_dir(&at) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) if lenient => {
            out.exact = false;
            out.unreadable = Some(e.to_string());
            return Ok((out, below));
        }
        Err(e) => {
            return Err(e).with_context(|| tr!("无法读取 {}", "cannot read {}", at.display()))
        }
    };
    // 索引里已经对上的名字，以及磁盘上对不上任何名字的条目。
    let mut matched: Vec<&OsStr> = Vec::new();
    let mut strays = Vec::new();
    for item in found {
        let is_dir = item.id.kind == Kind::Dir;
        if out.rel.as_os_str().is_empty() && item.name == ".git" {
            out.exact = false;
        } else if let Some((name, &entry)) = dir.files.get_key_value(&item.name) {
            matched.push(name);
            if index.entries[entry].is_plain(item.id.kind) {
                out.present.push(Present {
                    entry,
                    name: item.name,
                    id: item.id,
                    stream: item.stream,
                });
            }
        } else if let Some((name, sub)) = dir.dirs.get_key_value(&item.name).filter(|_| is_dir) {
            matched.push(name);
            below.push((
                out.rel.join(&item.name),
                sub,
                crate::fs::is_locked(&item.id),
            ));
        } else {
            strays.push(item);
        }
    }
    if RENAMES && !strays.is_empty() && matched.len() < dir.files.len() + dir.dirs.len() {
        // 文件系统不区分大小写和 Unicode 规范化形式，git 照常认为这些文件已跟踪，
        // 磁盘上的名字却可能是另一种写法。是不是同一个文件由文件系统说了算：
        // 用索引里的名字去问，得到的若是某个对不上名字的条目，就是它。
        let matched: HashSet<&OsStr> = matched.into_iter().collect();
        let missing = dir.files.keys().chain(dir.dirs.keys());
        for name in missing.filter(|n| !matched.contains(n.as_os_str())) {
            let Ok(id) = FileId::read(&at.join(name)) else {
                continue;
            };
            let Some(i) = strays.iter().position(|s| s.id.same_object(&id)) else {
                continue;
            };
            let item = &strays[i];
            if let Some(&entry) = dir.files.get(name) {
                if index.entries[entry].is_plain(item.id.kind) {
                    out.present.push(Present {
                        entry,
                        name: name.clone(),
                        id: item.id,
                        stream: item.stream,
                    });
                }
            } else if let Some(sub) = dir.dirs.get(name).filter(|_| item.id.kind == Kind::Dir) {
                below.push((out.rel.join(name), sub, crate::fs::is_locked(&item.id)));
            } else {
                continue;
            }
            strays.swap_remove(i);
            // 整个克隆会把磁盘上的写法带过去。
            out.renamed = true;
            out.exact = false;
        }
    }
    for item in strays {
        out.exact = false;
        out.unknown.push(Unknown {
            rel: out.rel.join(&item.name),
            is_dir: item.id.kind == Kind::Dir,
        });
    }
    out.exact &= out.present.len() == dir.files.len() && below.len() == dir.dirs.len();
    Ok((out, below))
}

/// 检出用的私有目录，以及决定怎样核对的信息。
pub struct Target<'a> {
    /// 已经存在的空目录，别人不知道它，之后由 git 补齐其余文件。
    pub tree: &'a Path,
    /// 目标工作区私有的 git 目录。
    pub git_dir: &'a Path,
    /// 要写入的索引文件。
    pub index: &'a Path,
    /// 尚不存在的临时目录。
    pub scratch: PathBuf,
    pub rules: &'a Rules,
    /// 克隆之后再全量核对一次内容。
    pub verify_content: bool,
}

/// 把有证据的文件克隆进私有目录并生成对应的索引；返回采纳的文件数。
pub fn place(
    git: &Git,
    state_dir: &Path,
    scan: &mut DonorScan,
    donor: &Path,
    target: &Target,
) -> Result<usize> {
    let tree = target.tree;
    let workspace = Workspace::new(
        git,
        target.git_dir,
        target.scratch.clone(),
        &scan.index,
        target.rules,
    );
    let trusted = vouched(scan, state_dir, donor, target.rules, &workspace)?;
    if trusted.is_empty() {
        return Ok(0);
    }
    checkpoint::reach("add.scanned");
    clone_into(scan, &trusted, donor, tree)?;
    checkpoint::reach("add.cloned");

    // 反正要全量核对内容时，不必再查映射。
    let (trusted, complete) = if target.verify_content {
        (trusted, true)
    } else {
        without_mapped(scan, trusted)
    };
    let trusted = still_the_same(scan, trusted, donor)?;
    let mut staged = inspect(scan, &trusted, tree)?;
    if target.verify_content || !complete {
        let items = staged.iter().map(|(p, id)| scan.item(p, *id)).collect();
        let verdicts = evidence::check(tree, target.rules, &workspace, items)?;
        let mut verdicts = verdicts.into_iter();
        staged.retain(|_| verdicts.next() == Some(Verdict::Same));
    }
    let staged: HashMap<usize, FileId> = staged.iter().map(|(p, id)| (p.entry, *id)).collect();
    // 没通过的不留下，由 git 从头写出。
    let rejected: Vec<PathBuf> = scan
        .present()
        .filter(|(_, p)| !staged.contains_key(&p.entry))
        .map(|(f, p)| f.rel.join(&p.name))
        .collect();
    sched::each(Channel::Metadata, rejected, |rel| {
        discard_staged(tree, &rel)
    })?;

    for i in 0..scan.index.entries.len() {
        match staged.get(&i) {
            Some(id) => scan.index.adopt(i, &Stat::from(id)),
            None => scan.index.invalidate(i),
        }
    }
    super::index::write_locked(target.index, &scan.index.serialize())?;
    Ok(staged.len())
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

/// 去掉此刻被别的程序以可写方式映射着的源文件：经映射写入不更新时间戳，身份看不出改动，
/// 克隆却已经带上了新内容。第二项为假表示无法查询其他进程，此时只能全部核对内容。
///
/// 必须在克隆之后、[`still_the_same`] 之前调用：映射在克隆时还在、此刻已经解除的，
/// 解除时时间戳已经更新，由后者发现。
#[cfg(target_os = "macos")]
fn without_mapped(scan: &DonorScan, trusted: HashSet<usize>) -> (HashSet<usize>, bool) {
    let key = |p: &Present| (p.id.dev, p.id.ino.0);
    let wanted = scan
        .present()
        .filter(|(_, p)| trusted.contains(&p.entry) && p.id.is_file())
        .map(|(_, p)| key(p))
        .collect();
    let (mapped, complete) = crate::fs::holders::mapped_writable(&wanted);
    if mapped.is_empty() {
        return (trusted, complete);
    }
    let kept = scan
        .present()
        .filter(|(_, p)| trusted.contains(&p.entry) && !mapped.contains(&key(p)))
        .map(|(_, p)| p.entry)
        .collect();
    (kept, complete)
}

#[cfg(not(target_os = "macos"))]
fn without_mapped(_: &DonorScan, trusted: HashSet<usize>) -> (HashSet<usize>, bool) {
    (trusted, true)
}

/// 内容有证据、且在目标提交中按同样方式检出的条目。
fn vouched(
    scan: &DonorScan,
    state_dir: &Path,
    donor: &Path,
    rules: &Rules,
    workspace: &Workspace,
) -> Result<HashSet<usize>> {
    let list: Vec<&Present> = scan
        .folders
        .iter()
        .filter(|f| scan.tainted.is_empty() || !scan.is_tainted(&f.rel))
        .flat_map(|f| &f.present)
        .filter(|p| p.id.kind != Kind::Symlink || rules.real_symlinks())
        // 克隆会带上锁定标志，这样的文件装不进目标，也删不掉；交给 git 写出。
        .filter(|p| !crate::fs::is_locked(&p.id))
        .collect();
    let items = list.iter().map(|p| scan.item(p, p.id)).collect();
    let ok = evidence::vouch(state_dir, donor, rules, workspace, items)?;
    Ok(list
        .iter()
        .zip(ok)
        .filter(|(_, ok)| *ok)
        .map(|(p, _)| p.entry)
        .collect())
}

/// 把可信的条目克隆到私有目录 `tree`。
fn clone_into(scan: &DonorScan, trusted: &HashSet<usize>, donor: &Path, tree: &Path) -> Result<()> {
    let at: HashMap<&Path, usize> = scan
        .folders
        .iter()
        .enumerate()
        .map(|(i, f)| (f.rel.as_path(), i))
        .collect();
    let parent = |f: &Folder| f.rel.parent().and_then(|p| at.get(p)).copied();
    // 自下而上：整棵子树都可信时，一次克隆整个目录。
    let mut whole: Vec<bool> = scan
        .folders
        .iter()
        .map(|f| {
            MERGE_DIRS
                && f.exact
                && !f.locked
                && f.present.iter().all(|p| trusted.contains(&p.entry))
        })
        .collect();
    // 根目录已经存在，不能整个克隆。
    if let Some(&root) = at.get(Path::new("")) {
        whole[root] = false;
    }
    let mut useful = vec![false; scan.folders.len()];
    for (i, f) in scan.folders.iter().enumerate().rev() {
        useful[i] |= f.present.iter().any(|p| trusted.contains(&p.entry));
        if let Some(up) = parent(f) {
            whole[up] &= whole[i];
            useful[up] |= useful[i];
        }
    }
    let mut work = Vec::new();
    for (i, f) in scan.folders.iter().enumerate() {
        let is_root = f.rel.as_os_str().is_empty();
        if !useful[i] || parent(f).is_some_and(|up| whole[up]) {
            continue;
        }
        if whole[i] {
            work.push(f.rel.clone());
            continue;
        }
        if !is_root {
            std::fs::create_dir(tree.join(&f.rel))?;
        }
        work.extend(
            f.present
                .iter()
                .filter(|p| trusted.contains(&p.entry))
                .map(|p| f.rel.join(&p.name)),
        );
    }
    sched::each(Channel::Metadata, work, |rel| {
        match clone_file(&donor.join(&rel), &tree.join(&rel)) {
            // 刚好被删除或改名，稍后由 git 检出。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other.with_context(|| tr!("克隆 {} 失败", "cannot clone {}", rel.display())),
        }
    })
}

fn identities(dir: &Path) -> Result<HashMap<OsString, FileId>> {
    match bulk::read_dir(dir) {
        Ok(found) => Ok(found.into_iter().map(|f| (f.name, f.id)).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e.into()),
    }
}

/// 克隆之后源文件的身份仍与核对时相同，才说明克隆的正是核对过的那份内容。
fn still_the_same(
    scan: &DonorScan,
    trusted: HashSet<usize>,
    donor: &Path,
) -> Result<HashSet<usize>> {
    let kept = sched::map(Channel::Read, scan.folders.iter().collect(), |f| {
        // 没有可采用的文件的目录（包括读不了的）不必再看。
        if !f.present.iter().any(|p| trusted.contains(&p.entry)) {
            return Ok(Vec::new());
        }
        let now = identities(&donor.join(&f.rel))?;
        Ok(f.present
            .iter()
            .filter(|p| trusted.contains(&p.entry))
            .filter(|p| match now.get(&p.name) {
                Some(id) => *id == p.id,
                // 磁盘上是另一种写法，列目录时对不上名字。
                None if f.renamed => {
                    FileId::read(&donor.join(&f.rel).join(&p.name)).is_ok_and(|id| id == p.id)
                }
                None => false,
            })
            .map(|p| p.entry)
            .collect::<Vec<_>>())
    })?;
    Ok(kept.into_iter().flatten().collect())
}

/// 读取暂存区中的身份，并剔除随整目录克隆混进来的其他文件。
fn inspect<'a>(
    scan: &'a DonorScan,
    trusted: &HashSet<usize>,
    tree: &Path,
) -> Result<Vec<(&'a Present, FileId)>> {
    let parts = sched::map(
        Channel::Read,
        scan.folders.iter().collect(),
        |f: &Folder| {
            let at = tree.join(&f.rel);
            let now = identities(&at)?;
            if let Some(dir) = scan.tree.find(&f.rel) {
                for (name, id) in &now {
                    let known = if id.kind == Kind::Dir {
                        dir.dirs.contains_key(name)
                    } else {
                        dir.files.contains_key(name)
                    };
                    if !known {
                        discard_staged(&at, Path::new(name))?;
                    }
                }
            }
            Ok(f.present
                .iter()
                .filter(|p| trusted.contains(&p.entry))
                .filter_map(|p| Some((p, *now.get(&p.name)?)))
                // 克隆保留类型、大小与修改时间。
                .filter(|(p, id)| {
                    (id.kind, id.size, id.mtime) == (p.id.kind, p.id.size, p.id.mtime)
                })
                .collect::<Vec<_>>())
        },
    )?;
    Ok(parts.into_iter().flatten().collect())
}

/// 一份检出好的源码：索引与它所在的目录。
pub type Checkout<'a> = (&'a Index, &'a Path);

/// `old` 里的缓存带到 `new` 之后，让 `new` 的源码在时间上与它们对得上：靠修改时间判断新旧的
/// 构建工具才不会把过期的产物当成最新的。返回改了多少个文件。
///
/// 只看 `old` 自己，不问缓存当初是照着哪个提交构建的：在 `old` 里，比缓存旧的文件就是缓存
/// 用过的那一份。所以内容相同的文件不能比 `old` 里的更旧，内容不同的一律设为现在。`old` 的
/// 索引读不出来（`None`）时全部设为现在，至多是多编译一些。
pub fn catch_up(new: Checkout, old: Option<Checkout>) -> Result<usize> {
    let mut known = HashMap::new();
    if let Some((index, tree)) = old {
        let times = Before::collect(index, tree)?;
        for (i, entry) in index.entries.iter().enumerate() {
            if let Some(id) = times.get(&local_path(&entry.path)) {
                known.insert(entry.path.as_slice(), (index.oid(i), id.mtime));
            }
        }
    }
    let (index, tree) = new;
    let found = Before::collect(index, tree)?;
    let now = SystemTime::now();
    let mut late = Vec::new();
    for (i, entry) in index.entries.iter().enumerate() {
        if !entry.is_regular() {
            continue;
        }
        let rel = local_path(&entry.path);
        let id = match found.get(&rel) {
            Some(id) => *id,
            // 磁盘上的名字与索引只差大小写或 Unicode 写法。上级目录是链接时那里是别处的
            // 文件，不能碰。
            None if parents(tree, &rel) == Parents::Real => match FileId::read(&tree.join(&rel)) {
                Ok(id) => id,
                Err(_) => continue,
            },
            None => continue,
        };
        if !id.is_file() {
            continue;
        }
        let time = match known.get(entry.path.as_slice()) {
            Some((oid, mtime)) if *oid == index.oid(i) => {
                if *mtime <= id.mtime {
                    continue;
                }
                let since = u64::try_from(*mtime).map(std::time::Duration::from_nanos);
                since.map_or(now, |since| UNIX_EPOCH + since)
            }
            _ => now,
        };
        late.push((rel, time));
    }
    let count = late.len();
    sched::each(Channel::Metadata, late, |(rel, time)| {
        let at = tree.join(rel);
        set_mtime(&at, time).with_context(|| tr!("无法更新 {}", "cannot update {}", at.display()))
    })?;
    Ok(count)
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
