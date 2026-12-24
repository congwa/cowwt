//! 选源：为新 worktree 挑选最合适的克隆来源。
//!
//! 源码和缓存始终来自同一个源。构建工具靠 mtime 判断新旧，
//! 混用两个目录的文件会让它误以为旧产物仍然有效。

use super::baseline::{self, Baseline};
use super::cmd::{capture, Git};
use super::repo::{Repo, Worktree};
use crate::config::Config;
use crate::fs::{can_clone, canonical};
use crate::lock::FileLock;
use crate::pattern::Match;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 参与比较的来源数量上限，避免 worktree 很多时选源本身变慢。
const MAX_CANDIDATES: usize = 8;
/// 探测缓存时向下查看的目录层数，覆盖常见的 monorepo 布局。
const CACHE_PROBE_DEPTH: usize = 2;
/// 目录型缓存远比单个配置文件有价值。
const DIR_WEIGHT: usize = 100;

#[derive(Debug, Clone)]
pub struct Donor {
    pub root: PathBuf,
    pub index: PathBuf,
    pub head: String,
    /// 源为基线时的公共 git 目录；普通 worktree 为 `None`。
    detached_git_dir: Option<PathBuf>,
}

impl Donor {
    pub fn from_worktree(w: &Worktree) -> Option<Self> {
        if w.bare {
            return None;
        }
        Some(Self {
            root: w.root.clone(),
            index: w.git_dir()?.join("index"),
            head: w.head.clone()?,
            detached_git_dir: None,
        })
    }

    pub fn from_baseline(repo: &Repo, b: &Baseline) -> Self {
        Self {
            root: b.tree(repo),
            index: b.index(repo),
            head: b.commit.clone(),
            detached_git_dir: Some(repo.common_dir.clone()),
        }
    }

    pub fn is_baseline(&self) -> bool {
        self.detached_git_dir.is_some()
    }

    /// 在该源的上下文里执行 git，使用指定的索引文件。
    pub fn git(&self, git: &Git, index: &Path) -> Command {
        match &self.detached_git_dir {
            Some(dir) => git.detached(dir, &self.root, index),
            None => {
                let mut cmd = git.at(&self.root);
                cmd.env("GIT_INDEX_FILE", index);
                cmd
            }
        }
    }

    /// 用来实测克隆能力的样本文件，必须与工作区内容同卷。
    fn sample(&self) -> PathBuf {
        if self.is_baseline() {
            return self.index.clone();
        }
        let dot = self.root.join(".git");
        if dot.is_dir() {
            dot.join("HEAD")
        } else {
            dot
        }
    }

    /// 该源的 worktree 私有配置会改变检出内容时，它的文件不能代表标准检出结果。
    pub fn has_private_checkout_config(&self) -> bool {
        self.index
            .parent()
            .is_some_and(|dir| checkout_config_in(&dir.join("config.worktree")))
    }

    pub fn shares_storage_with(&self, dst_dir: &Path) -> bool {
        can_clone(&self.sample(), dst_dir)
    }
}

pub fn checkout_config_in(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| {
        let t = t.to_ascii_lowercase();
        ["autocrlf", "eol", "filter", "sparse", "symlinks"]
            .iter()
            .any(|k| t.contains(k))
    })
}

/// 选中的源，以及读取基线期间必须持有的共享锁。
pub struct Selected {
    pub donor: Donor,
    /// 源与目标提交之间内容不同的路径。
    pub changed: Vec<Vec<u8>>,
    _lock: Option<FileLock>,
}

/// 为目标提交选源。`dst` 用来实测能否共享存储，`exclude` 中的目录不参与。
pub fn select(
    repo: &Repo,
    target: &str,
    dst: &Path,
    cfg: &Config,
    want_caches: bool,
    exclude: &[PathBuf],
) -> Option<Selected> {
    let excluded: Vec<PathBuf> = exclude
        .iter()
        .map(|p| p.as_path())
        .chain([dst])
        .map(canonical)
        .collect();
    let mut lock = None;
    let mut candidates = Vec::new();
    if cfg.warm_baseline && Baseline::current(repo).is_some() {
        lock = baseline::read_lock(repo).ok();
        // 加锁前后可能刚好切换了一代，重新读取。
        if let (Some(_), Some(b)) = (&lock, Baseline::current(repo)) {
            candidates.push(Donor::from_baseline(repo, &b));
        }
    }
    let mut trees: Vec<Donor> = repo
        .worktrees()
        .ok()?
        .iter()
        .filter_map(Donor::from_worktree)
        .filter(|d| d.index.is_file() && !excluded.contains(&canonical(&d.root)))
        .collect();
    // 稳定排序：与目标提交一致的在前，其余保持 git 的列出顺序（主工作区最先）。
    trees.sort_by_key(|d| d.head != target);
    candidates.extend(trees);
    candidates.truncate(MAX_CANDIDATES);

    let mut best: Option<(usize, usize, Donor, Vec<Vec<u8>>)> = None;
    for donor in candidates {
        if !donor.shares_storage_with(dst) {
            continue;
        }
        let Some(changed) = changed_paths(repo, &donor.head, target) else {
            continue;
        };
        let caches = if want_caches {
            cache_score(&donor.root, cfg)
        } else {
            0
        };
        let better = best.as_ref().is_none_or(|(c, n, ..)| {
            (caches, std::cmp::Reverse(changed.len())) > (*c, std::cmp::Reverse(*n))
        });
        if better {
            best = Some((caches, changed.len(), donor, changed));
        }
    }
    let (_, _, donor, changed) = best?;
    Some(Selected {
        _lock: lock.filter(|_| donor.is_baseline()),
        donor,
        changed,
    })
}

/// 两个提交之间不同的路径；对象缺失（例如已被回收）时返回 `None`。
pub fn changed_paths(repo: &Repo, from: &str, to: &str) -> Option<Vec<Vec<u8>>> {
    if from == to {
        return Some(Vec::new());
    }
    let out = capture(repo.git_cmd().args([
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        from,
        to,
    ]))
    .ok()?;
    Some(
        out.split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

/// 粗略评估某个目录拥有多少可复用的缓存。
pub fn cache_score(root: &Path, cfg: &Config) -> usize {
    fn visit(dir: &Path, rel: &str, depth: usize, cfg: &Config) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut score = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if wanted(&child, cfg) {
                score += if is_dir { DIR_WEIGHT } else { 1 };
            } else if is_dir && depth > 0 && !name.starts_with('.') {
                score += visit(&entry.path(), &child, depth - 1, cfg);
            }
        }
        score
    }
    visit(root, "", CACHE_PROBE_DEPTH, cfg)
}

/// 路径是否命中缓存白名单且未被排除。
pub fn wanted(rel: &str, cfg: &Config) -> bool {
    let hit = |list: &[crate::pattern::Pattern]| list.iter().any(|p| p.matches(rel) == Match::Full);
    hit(&cfg.include) && !hit(&cfg.exclude)
}
