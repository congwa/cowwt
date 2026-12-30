//! 来源里被跟踪的源码：列出、克隆有内容证据的文件并核对身份，其余交给 git 写出。

use super::inputs::is_input;
use crate::checkpoint;
use crate::evidence::{self, Item, Rules, Verdict, Workspace};
use crate::facts::Donor;
use crate::fs::{
    self, bulk, clone_dir, clone_file, is_elsewhere, is_locked, unique_sibling, FileId, Gap, Kind,
    Scanned, Stat, Why,
};
use crate::git::cmd::plain_index;
use crate::git::index::{HashKind, Index};
use crate::git::tracked::{identities, local_path, Dir};
use crate::git::Git;
use crate::sched::{self, Channel};
use crate::txn::discard_staged;
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 内容会影响其他文件检出结果的文件。
const RULE_FILES: [&str; 2] = [".gitattributes", ".lfsconfig"];
/// 文件系统通常不区分文件名的大小写与 Unicode 规范化形式的平台。
const RENAMES: bool = cfg!(target_os = "macos");
/// 只有支持目录级克隆的平台才值得把整目录合并成一次操作。
const MERGE_DIRS: bool = cfg!(target_os = "macos");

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
    /// 带有锁定标志的条目，包括下一级目录。
    locked: Vec<PathBuf>,
    /// 有条目在磁盘上的名字与索引里的写法不同（大小写或 Unicode 规范化形式），
    /// 这里一律用索引里的名字。
    renamed: bool,
    unknown: Vec<Unknown>,
}

/// 一次源扫描的结果。
pub struct Listing {
    index: Index,
    index_mtime: (u32, u32),
    tree: Dir,
    /// 父目录在前。
    folders: Vec<Folder>,
    unknown: Vec<Unknown>,
    /// 目标提交中 [`RULE_FILES`] 与源索引不同的目录，其下文件的检出结果可能不同。
    tainted: Vec<PathBuf>,
    /// 目标提交中与源索引不同的 [`is_input`] 文件；没有比较过时为 `None`。
    differing: Option<Vec<PathBuf>>,
}

/// 可用于去重的被跟踪文件。
pub struct Candidate<'a> {
    pub rel: PathBuf,
    pub oid: &'a [u8],
    pub id: FileId,
    pub stream: Option<u64>,
}

impl Listing {
    pub fn unknown(&self) -> &[Unknown] {
        &self.unknown
    }

    pub(super) fn differing(&self) -> Option<&[PathBuf]> {
        self.differing.as_deref()
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// `rel` 被跟踪，或者下面有被跟踪的内容。
    pub fn tracks(&self, rel: &Path) -> bool {
        let mut dir = &self.tree;
        let mut parts = rel.iter().peekable();
        while let Some(name) = parts.next() {
            match dir.dirs.get(name) {
                Some(below) => dir = below,
                None => return parts.peek().is_none() && dir.files.contains_key(name),
            }
        }
        true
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

/// 列出来源。`target` 是即将检出的提交；只列出文件、不打算带入任何内容时不需要。
///
/// 缺口里的文件不在清单里：新建时由 git 写出，其他用途由调用方决定。
pub fn list(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    target: Option<&str>,
    scratch: &Path,
) -> Result<Scanned<Listing>> {
    // 先取时间再读内容：期间索引若被改写，只会让判断更保守。
    let mtime = Stat::read(&donor.index)
        .with_context(|| pick("无法读取源索引", "cannot read the source index"))?
        .mtime;
    let index = read_index(git, donor, hash, scratch)?;
    let comparing = target
        .map(|commit| Comparing::start(git, donor, &index, commit, scratch))
        .transpose()?;
    let (mut listing, gaps) = survey(donor, index, mtime)?;
    if let Some(comparing) = comparing {
        let changed = comparing.changed()?;
        let is_rule = |p: &&PathBuf| {
            let mut names = RULE_FILES.iter();
            names.any(|n| p.file_name() == Some(OsStr::new(n)))
        };
        let rules = changed.iter().filter(is_rule);
        listing.tainted = rules
            .map(|p| p.parent().unwrap_or(Path::new("")).to_path_buf())
            .collect();
        listing.differing = Some(changed.into_iter().filter(|p| is_input(p)).collect());
    }
    Ok(Scanned::new(listing, gaps))
}

/// 读取源的索引。拆分索引与稀疏目录索引让 git 在临时副本上转换，不改动源的索引。
pub(crate) fn read_index(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    scratch: &Path,
) -> Result<Index> {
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
    fn changed(self) -> Result<Vec<PathBuf>> {
        let out = self.child.wait_with_output();
        let _ = std::fs::remove_file(&self.copy);
        let out = out?;
        anyhow::ensure!(out.status.success(), "git diff-index failed");
        Ok(out
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(local_path)
            .collect())
    }
}

#[allow(clippy::disallowed_methods)]
fn converted(git: &Git, donor: &Donor, hash: HashKind, scratch: &Path) -> Result<Index> {
    std::fs::create_dir_all(scratch)?;
    let tmp = unique_sibling(&scratch.join("index"));
    let result = (|| {
        // 保留修改时间：git 靠它判断哪些条目可能在写入索引的同一时刻又被改动。
        fs::copy_file(&donor.index, &tmp)?;
        let mut cmd = donor.git(git, &tmp);
        plain_index(&mut cmd);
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

fn survey(donor: &Donor, index: Index, index_mtime: (u32, u32)) -> Result<(Listing, Vec<Gap>)> {
    let tree = Dir::build(&index);
    let dev = FileId::read(&donor.root)?.dev;
    let seed = vec![(PathBuf::new(), &tree)];
    let found = sched::walk(Channel::Read, seed, |(rel, dir), more| {
        let mut gaps = Vec::new();
        let (folder, below) = visit(&donor.root, dev, &index, dir, rel, &mut gaps)?;
        more.extend(below);
        Ok((folder, gaps))
    })?;
    let (mut folders, gaps): (Vec<Folder>, Vec<Vec<Gap>>) = found.into_iter().unzip();
    let mut gaps: Vec<Gap> = gaps.into_iter().flatten().collect();
    gaps.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    // 按字节排序时，父目录是子目录的前缀，总在前面。
    folders.sort_unstable_by(|a, b| a.rel.as_os_str().cmp(b.rel.as_os_str()));
    let unknown = folders
        .iter_mut()
        .flat_map(|f| std::mem::take(&mut f.unknown))
        .collect();
    let listing = Listing {
        index,
        index_mtime,
        tree,
        folders,
        unknown,
        tainted: Vec::new(),
        differing: None,
    };
    Ok((listing, gaps))
}

type Below<'a> = Vec<(PathBuf, &'a Dir)>;

fn visit<'a>(
    root: &Path,
    dev: u64,
    index: &Index,
    dir: &'a Dir,
    rel: PathBuf,
    gaps: &mut Vec<Gap>,
) -> Result<(Folder, Below<'a>)> {
    let mut below = Vec::new();
    let mut out = Folder {
        rel,
        present: Vec::new(),
        exact: true,
        locked: Vec::new(),
        renamed: false,
        unknown: Vec::new(),
    };
    let at = root.join(&out.rel);
    let mut missed = |rel: &Path, why| {
        gaps.push(Gap {
            rel: rel.to_path_buf(),
            why,
        });
    };
    let found = match bulk::read_dir(&at) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            out.exact = false;
            missed(&out.rel, Why::Unreadable(e));
            return Ok((out, below));
        }
    };
    if !found.is_empty() && found.iter().all(|f| is_elsewhere(&f.id, dev)) {
        out.exact = false;
        missed(&out.rel, Why::OtherVolume);
        return Ok((out, below));
    }
    // 索引里已经对上的名字，以及磁盘上对不上任何名字的条目。
    let mut matched: Vec<&OsStr> = Vec::new();
    let mut strays = Vec::new();
    for item in found {
        let is_dir = item.id.kind == Kind::Dir;
        if is_elsewhere(&item.id, dev) {
            out.exact = false;
            missed(&out.rel.join(&item.name), Why::OtherVolume);
            continue;
        }
        if is_locked(&item.id) {
            out.locked.push(out.rel.join(&item.name));
        }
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
            below.push((out.rel.join(&item.name), sub));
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
                below.push((out.rel.join(name), sub));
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

/// 怎样核对克隆到的源码。
pub struct Checks<'a> {
    /// 目标工作区私有的 git 目录。
    pub git_dir: &'a Path,
    /// 尚不存在的临时目录。
    pub scratch: PathBuf,
    pub rules: &'a Rules,
    /// 克隆之后再全量核对一次内容。
    pub verify_content: bool,
}

/// 把有证据的文件克隆进空目录 `tree`，返回采纳的文件数。清单里的索引随之更新：
/// 采纳的条目登记副本的状态，其余的作废，由 git 写出。
pub fn copy(
    git: &Git,
    state_dir: &Path,
    scan: &mut Listing,
    donor: &Path,
    tree: &Path,
    target: &Checks,
) -> Result<usize> {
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
    Ok(staged.len())
}

/// 去掉此刻被别的程序以可写方式映射着的源文件：经映射写入不更新时间戳，身份看不出改动，
/// 克隆却已经带上了新内容。第二项为假表示无法查询其他进程，此时只能全部核对内容。
///
/// 必须在克隆之后、[`still_the_same`] 之前调用：映射在克隆时还在、此刻已经解除的，
/// 解除时时间戳已经更新，由后者发现。
#[cfg(target_os = "macos")]
fn without_mapped(scan: &Listing, trusted: HashSet<usize>) -> (HashSet<usize>, bool) {
    let key = |p: &Present| (p.id.dev, p.id.ino.0);
    let wanted = scan
        .present()
        .filter(|(_, p)| trusted.contains(&p.entry) && p.id.is_file())
        .map(|(_, p)| key(p))
        .collect();
    let (mapped, complete) = fs::holders::mapped_writable(&wanted);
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
fn without_mapped(_: &Listing, trusted: HashSet<usize>) -> (HashSet<usize>, bool) {
    (trusted, true)
}

/// 内容有证据、且在目标提交中按同样方式检出的条目。
fn vouched(
    scan: &Listing,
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
fn clone_into(scan: &Listing, trusted: &HashSet<usize>, donor: &Path, tree: &Path) -> Result<()> {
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
        .map(|f| MERGE_DIRS && f.exact && f.present.iter().all(|p| trusted.contains(&p.entry)))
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
    let locked: Vec<&PathBuf> = scan.folders.iter().flat_map(|f| &f.locked).collect();
    let mut work = Vec::new();
    for (i, f) in scan.folders.iter().enumerate() {
        let is_root = f.rel.as_os_str().is_empty();
        if !useful[i] || parent(f).is_some_and(|up| whole[up]) {
            continue;
        }
        if whole[i] {
            work.push((f.rel.clone(), true));
            continue;
        }
        if !is_root {
            std::fs::create_dir(tree.join(&f.rel))?;
        }
        work.extend(
            f.present
                .iter()
                .filter(|p| trusted.contains(&p.entry))
                .map(|p| (f.rel.join(&p.name), false)),
        );
    }
    sched::each(Channel::Metadata, work, |(rel, is_dir)| {
        let (from, to) = (donor.join(&rel), tree.join(&rel));
        let done = if is_dir {
            let inside = locked.iter().filter_map(|at| at.strip_prefix(&rel).ok());
            clone_dir(&from, &to, inside).unwrap_or(Err(std::io::ErrorKind::Unsupported.into()))
        } else {
            clone_file(&from, &to)
        };
        match done {
            // 刚好被删除或改名，稍后由 git 检出。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other.with_context(|| tr!("克隆 {} 失败", "cannot clone {}", rel.display())),
        }
    })
}

/// 克隆之后源文件的身份仍与核对时相同，才说明克隆的正是核对过的那份内容。
fn still_the_same(scan: &Listing, trusted: HashSet<usize>, donor: &Path) -> Result<HashSet<usize>> {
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
    scan: &'a Listing,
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
