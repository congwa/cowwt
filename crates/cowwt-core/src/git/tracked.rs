//! 被跟踪源码的克隆：只取源中“确定干净”的文件，其余交给 git 检出。

use super::cmd::Git;
use super::donor::Donor;
use super::index::{HashKind, Index};
use crate::fs::{clone_file, pool, remove_any, unique_sibling, Stat};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use rayon::prelude::*;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;

const ATTRIBUTES: &str = ".gitattributes";
/// 可疑条目超过这个数量，且占比超过下面的比例时，才值得让 git 重新核对一次索引。
const REFRESH_MIN: usize = 64;
const REFRESH_RATIO: usize = 10;
/// LFS 指针文件的大小范围与开头。
const LFS_POINTER_SIZE: std::ops::RangeInclusive<u64> = 100..=1024;
const LFS_POINTER_HEAD: &[u8] = b"version https://git-lfs";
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

enum Op {
    MakeDir(PathBuf),
    CloneDir(PathBuf),
    CloneFile(PathBuf),
}

#[derive(Default)]
struct Survey {
    /// 目录内的一切都可以原样带走。
    whole: bool,
    ops: Vec<Op>,
    trusted: Vec<usize>,
    /// 存在于磁盘但不可信的条目：可能被改动过，也可能只是时间戳不足以证明没改。
    doubtful: Vec<usize>,
    unknown: Vec<Unknown>,
}

struct SurveyContext<'a> {
    root: &'a Path,
    index: &'a Index,
    index_mtime: (u32, u32),
    /// `.gitattributes` 发生变化的目录，其下文件的检出结果可能不同。
    tainted: Vec<PathBuf>,
    has_lfs: bool,
}

/// 一次源扫描的结果。
pub struct DonorScan {
    index: Index,
    tree: Dir,
    survey: Survey,
}

impl DonorScan {
    pub fn unknown(&self) -> &[Unknown] {
        &self.survey.unknown
    }

    /// 磁盘上的普通文件：相对路径与索引记录的对象 ID，可信的排在最后。
    /// 其中可疑的条目内容未必与对象 ID 一致，调用方必须自行比较内容。
    pub fn candidates(&self) -> impl Iterator<Item = (PathBuf, &[u8])> {
        self.survey
            .doubtful
            .iter()
            .chain(&self.survey.trusted)
            .filter(|&&i| self.index.entries[i].is_regular())
            .map(|&i| (local_path(&self.index.entries[i].path), self.index.oid(i)))
    }

    /// 源索引中的条目总数。
    pub fn total(&self) -> usize {
        self.index.entries.len()
    }

    pub fn trusted(&self) -> usize {
        self.survey.trusted.len()
    }
}

/// 扫描源目录。`changed` 是源与目标提交之间不同的路径。
pub fn scan(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    changed: &[Vec<u8>],
    scratch: &Path,
) -> Result<DonorScan> {
    let tainted: Vec<PathBuf> = changed
        .iter()
        .map(|p| local_path(p))
        .filter(|p| p.file_name() == Some(OsStr::new(ATTRIBUTES)))
        .map(|p| p.parent().unwrap_or(Path::new("")).to_path_buf())
        .collect();

    let direct = std::fs::read(&donor.index)
        .with_context(|| pick("无法读取源索引", "cannot read the source index"))
        .and_then(|bytes| Index::parse(bytes, hash))
        .and_then(|index| survey(donor, index, Stat::read(&donor.index)?.mtime, &tainted));
    if let Ok(done) = &direct {
        let doubtful = done.survey.doubtful.len();
        if doubtful < REFRESH_MIN || doubtful * REFRESH_RATIO < done.index.entries.len() {
            return direct;
        }
    }
    // 索引格式需要转换，或 stat 大面积过期：让 git 在临时副本上核对，不改动源的索引。
    refreshed(git, donor, hash, &tainted, scratch).or(direct)
}

fn refreshed(
    git: &Git,
    donor: &Donor,
    hash: HashKind,
    tainted: &[PathBuf],
    scratch: &Path,
) -> Result<DonorScan> {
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
        let index = Index::parse(std::fs::read(&tmp)?, hash)?;
        survey(donor, index, Stat::read(&tmp)?.mtime, tainted)
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

fn survey(
    donor: &Donor,
    index: Index,
    index_mtime: (u32, u32),
    tainted: &[PathBuf],
) -> Result<DonorScan> {
    let tree = Dir::build(&index);
    let ctx = SurveyContext {
        root: &donor.root,
        index: &index,
        index_mtime,
        tainted: tainted.to_vec(),
        has_lfs: uses_lfs(&donor.root, &index),
    };
    let survey = pool().install(|| visit(&ctx, &tree, Path::new(""), false))?;
    Ok(DonorScan {
        index,
        tree,
        survey,
    })
}

fn uses_lfs(root: &Path, index: &Index) -> bool {
    index
        .entries
        .iter()
        .filter(|e| e.path.ends_with(ATTRIBUTES.as_bytes()))
        .any(|e| {
            std::fs::read_to_string(root.join(local_path(&e.path)))
                .is_ok_and(|t| t.contains("filter=lfs"))
        })
}

fn visit(ctx: &SurveyContext, dir: &Dir, rel: &Path, mut taint: bool) -> std::io::Result<Survey> {
    let mut out = Survey {
        whole: true,
        ..Default::default()
    };
    let entries: Vec<_> = match std::fs::read_dir(ctx.root.join(rel)) {
        Ok(it) => it.collect::<std::io::Result<_>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    let trusted = |name: &OsStr, i: usize| {
        let path = rel.join(name);
        Stat::read(&ctx.root.join(&path)).is_ok_and(|st| {
            ctx.index.entries[i].matches(&st, ctx.index_mtime)
                && !(ctx.has_lfs && is_lfs_pointer(&ctx.root.join(&path)))
        })
    };
    // 先看属性文件：它被改动、未跟踪或在目标提交中不同，都会影响整个子树的检出结果。
    taint |= ctx.tainted.iter().any(|t| t == rel)
        || entries.iter().any(|e| e.file_name() == ATTRIBUTES)
            && !dir
                .files
                .get(OsStr::new(ATTRIBUTES))
                .is_some_and(|&i| trusted(OsStr::new(ATTRIBUTES), i));

    let mut subdirs = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let ft = entry.file_type()?;
        if rel.as_os_str().is_empty() && name == ".git" {
            out.whole = false;
        } else if let Some(&i) = dir.files.get(&name) {
            if taint || !trusted(&name, i) {
                out.whole = false;
                if !taint && !ft.is_dir() {
                    out.doubtful.push(i);
                }
            } else {
                out.trusted.push(i);
                out.ops.push(Op::CloneFile(rel.join(&name)));
            }
        } else if let Some(sub) = dir.dirs.get(&name).filter(|_| ft.is_dir()) {
            subdirs.push((sub, rel.join(&name)));
        } else {
            out.whole = false;
            out.unknown.push(Unknown {
                rel: rel.join(&name),
                is_dir: ft.is_dir(),
            });
        }
    }
    let nested = subdirs
        .into_par_iter()
        .map(|(sub, path)| visit(ctx, sub, &path, taint))
        .collect::<std::io::Result<Vec<_>>>()?;
    for sub in nested {
        out.whole &= sub.whole;
        out.ops.extend(sub.ops);
        out.trusted.extend(sub.trusted);
        out.doubtful.extend(sub.doubtful);
        out.unknown.extend(sub.unknown);
    }
    if out.ops.is_empty() {
        return Ok(out);
    }
    if MERGE_DIRS && out.whole && !rel.as_os_str().is_empty() {
        out.ops = vec![Op::CloneDir(rel.to_path_buf())];
    } else if !rel.as_os_str().is_empty() {
        out.ops.insert(0, Op::MakeDir(rel.to_path_buf()));
    }
    Ok(out)
}

/// 源里若是没有下载的 LFS 指针，新工作区应当由 git 重新取回真实内容。
fn is_lfs_pointer(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| LFS_POINTER_SIZE.contains(&m.len()))
    {
        return false;
    }
    let mut head = [0u8; LFS_POINTER_HEAD.len()];
    file.read_exact(&mut head).is_ok() && head == LFS_POINTER_HEAD
}

/// 把可信文件克隆到 `dst` 并生成对应的索引；返回实际采纳的文件数。
pub fn place(scan: &mut DonorScan, src: &Path, dst: &Path, index_out: &Path) -> Result<usize> {
    let ops = std::mem::take(&mut scan.survey.ops);
    let mut clones = Vec::new();
    let mut merged = Vec::new();
    for op in ops {
        match op {
            // 父目录总是先于子目录出现。
            Op::MakeDir(rel) => std::fs::create_dir(dst.join(rel))?,
            Op::CloneDir(rel) => merged.push(rel),
            Op::CloneFile(rel) => clones.push(rel),
        }
    }
    let tree = &scan.tree;
    pool().install(|| -> Result<()> {
        merged.par_iter().try_for_each(|rel| -> Result<()> {
            crate::interrupt::check()?;
            clone_file(&src.join(rel), &dst.join(rel))?;
            if let Some(dir) = tree.find(rel) {
                purge_strangers(dir, &dst.join(rel))?;
            }
            Ok(())
        })?;
        clones.par_iter().try_for_each(|rel| {
            crate::interrupt::check()?;
            match clone_file(&src.join(rel), &dst.join(rel)) {
                // 源文件刚好被删除或改名，稍后由 git 检出。
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => {
                    other.with_context(|| tr!("克隆 {} 失败", "cannot clone {}", rel.display()))
                }
            }
        })
    })?;

    let index = &scan.index;
    let placed: HashMap<usize, Stat> = pool().install(|| {
        scan.survey
            .trusted
            .par_iter()
            .filter_map(|&i| {
                let st = Stat::read(&dst.join(local_path(&index.entries[i].path))).ok()?;
                index.entries[i].matches_clone(&st).then_some((i, st))
            })
            .collect()
    });
    for i in 0..scan.index.entries.len() {
        match placed.get(&i) {
            Some(st) => scan.index.adopt(i, st),
            None => scan.index.invalidate(i),
        }
    }
    std::fs::write(index_out, scan.index.serialize())?;
    Ok(placed.len())
}

/// 扫描之后、克隆之前出现在源目录里的新文件会被整目录克隆带过来，在这里剔除。
fn purge_strangers(dir: &Dir, path: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        match dir.dirs.get(&name) {
            Some(sub) if entry.file_type()?.is_dir() => purge_strangers(sub, &entry.path())?,
            _ if dir.files.contains_key(&name) => {}
            _ => remove_any(&entry.path())?,
        }
    }
    Ok(())
}
