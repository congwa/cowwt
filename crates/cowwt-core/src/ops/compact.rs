//! 对已经存在的工作区事后去重：内容相同的文件改为共享数据块。

use super::fill::worktree_roots;
use crate::config::Config;
use crate::fs::{clone_file, first_extent, pool, remove_any, scan_tree, set_mtime, unique_sibling};
use crate::git::cmd::run as run_cmd;
use crate::git::donor::{wanted, Donor};
use crate::git::tracked::{self, DonorScan};
use crate::git::{Repo, Worktree};
use crate::pattern::Match;
use anyhow::{ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 小于一个数据块的文件没有节省空间的意义。
const MIN_SIZE: u64 = 4096;
const COMPARE_BUF: usize = 128 * 1024;

#[derive(Debug, Default)]
pub struct Report {
    pub linked: u64,
    pub saved: u64,
    pub already_shared: u64,
}

#[derive(Default)]
struct Counters {
    linked: AtomicU64,
    saved: AtomicU64,
    shared: AtomicU64,
}

/// 让 `tree` 与 `reference` 共享内容相同的文件。`caches` 为真时同时处理忽略缓存。
pub fn run(
    repo: &Repo,
    cfg: &Config,
    tree: &Worktree,
    reference: &Worktree,
    caches: bool,
) -> Result<Report> {
    let target = Donor::from_worktree(tree).with_context(|| {
        pick(
            "该工作区没有可用的索引",
            "this worktree has no usable index",
        )
    })?;
    let source = Donor::from_worktree(reference).with_context(|| {
        pick(
            "参考工作区没有可用的索引",
            "the reference worktree has no usable index",
        )
    })?;
    ensure!(
        source.shares_storage_with(&tree.root),
        tr!(
            "{} 与参考工作区之间无法写时复制",
            "copy-on-write is not possible between {} and the reference worktree",
            tree.root.display()
        )
    );
    let scan = |d: &Donor| tracked::scan(&repo.git, d, repo.hash, &[], &repo.state_dir());
    let (theirs, ours) = (scan(&source)?, scan(&target)?);

    let mut pairs = tracked_pairs(&source.root, &theirs, &target.root, &ours);
    if caches {
        pairs.extend(cache_pairs(repo, cfg, &source.root, &target.root, &ours)?);
    }
    let counters = Counters::default();
    pool().install(|| {
        pairs.par_iter().try_for_each(|(from, to)| -> Result<()> {
            crate::interrupt::check()?;
            relink(from, to, &counters)
                .with_context(|| tr!("处理 {} 失败", "cannot process {}", to.display()))
        })
    })?;
    // 文件换了 inode，让 git 重新核对一次，之后的 status 才不会变慢。
    run_cmd(
        repo.git
            .at(&tree.root)
            .args(["update-index", "-q", "--refresh"]),
    )?;
    Ok(Report {
        linked: counters.linked.into_inner(),
        saved: counters.saved.into_inner(),
        already_shared: counters.shared.into_inner(),
    })
}

/// 按对象 ID 配对，文件改过名也能识别。刚检出的文件常因时间戳与索引相同而可疑，
/// 这里不必排除：替换之前会逐字节比较内容。
fn tracked_pairs(
    src: &Path,
    theirs: &DonorScan,
    dst: &Path,
    ours: &DonorScan,
) -> Vec<(PathBuf, PathBuf)> {
    let by_oid: HashMap<&[u8], PathBuf> = theirs.candidates().map(|(p, o)| (o, p)).collect();
    ours.candidates()
        .filter_map(|(path, oid)| Some((src.join(by_oid.get(oid)?), dst.join(path))))
        .collect()
}

/// 两边相同位置的缓存文件。
fn cache_pairs(
    repo: &Repo,
    cfg: &Config,
    src: &Path,
    dst: &Path,
    ours: &DonorScan,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let worktrees = worktree_roots(repo);
    let mut pairs = Vec::new();
    for item in ours.unknown() {
        let rel = item.rel.to_string_lossy().replace('\\', "/");
        if !item.is_dir || !wanted(&rel, cfg) || !src.join(&item.rel).is_dir() {
            continue;
        }
        let base = dst.join(&item.rel);
        let scan = scan_tree(&base, &|p| {
            let full = item.rel.join(p);
            let name = full.to_string_lossy().replace('\\', "/");
            worktrees.contains(&dst.join(&full))
                || cfg.exclude.iter().any(|x| x.matches(&name) == Match::Full)
        })?;
        pairs.extend(
            scan.files
                .into_iter()
                .map(|p| (src.join(&item.rel).join(&p), base.join(&p))),
        );
    }
    Ok(pairs)
}

fn relink(from: &Path, to: &Path, counters: &Counters) -> Result<()> {
    let (Ok(theirs), Ok(before)) = (from.symlink_metadata(), to.symlink_metadata()) else {
        return Ok(());
    };
    if !theirs.is_file()
        || !before.is_file()
        || before.len() < MIN_SIZE
        || theirs.len() != before.len()
        || is_hard_linked(&before)
    {
        return Ok(());
    }
    if let (Some(a), Some(b)) = (first_extent(from)?, first_extent(to)?) {
        if a == b {
            counters.shared.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }
    if !same_content(from, to)? {
        return Ok(());
    }
    let tmp = unique_sibling(to);
    let result = (|| -> io::Result<bool> {
        clone_file(from, &tmp)?;
        set_mtime(&tmp, before.modified()?)?;
        std::fs::set_permissions(&tmp, before.permissions())?;
        // 比较期间文件被改动过就放弃，绝不覆盖新内容。
        let now = to.symlink_metadata()?;
        if now.len() != before.len() || now.modified()? != before.modified()? {
            return Ok(false);
        }
        std::fs::rename(&tmp, to)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = remove_any(&tmp);
    }
    if result? {
        counters.linked.fetch_add(1, Ordering::Relaxed);
        counters.saved.fetch_add(before.len(), Ordering::Relaxed);
    }
    Ok(())
}

/// 硬链接的文件（例如包管理器全局仓库）本来就共享存储，替换反而会拆散它们。
#[cfg(unix)]
fn is_hard_linked(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) > 1
}

#[cfg(not(unix))]
fn is_hard_linked(_: &std::fs::Metadata) -> bool {
    false
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut x, mut y) = (vec![0; COMPARE_BUF], vec![0; COMPARE_BUF]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        match b.read_exact(&mut y[..n]) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            other => other?,
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}
