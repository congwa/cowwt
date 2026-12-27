//! 选源：为新 worktree 挑选最合适的克隆来源。
//!
//! 源码和目录型缓存始终来自同一个源。构建工具靠 mtime 判断新旧，
//! 混用两个目录的文件会让它误以为旧产物仍然有效。
//! `.env` 这类单个文件代表的是环境而不是构建产物，另行选源，见 [`local_root`]。

use super::baseline::{self, Baseline};
use super::cmd::{pipe, Git};
use super::repo::{Repo, Worktree};
use super::tracked::local_path;
use crate::config::{Config, LocalFrom};
use crate::fs::{can_clone, canonical};
use crate::lock::FileLock;
use crate::pattern::Match;
use crate::txn::leaving::{self, Reading};
use cowwt_git_shim::tr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 参与比较的来源数量上限，避免 worktree 很多时选源本身变慢。
const MAX_CANDIDATES: usize = 8;
/// 探测缓存时向下查看的目录层数，覆盖常见的 monorepo 布局。
const CACHE_PROBE_DEPTH: usize = 2;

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

/// 选中的源，以及读取它期间必须持有的锁。
pub struct Selected {
    pub donor: Donor,
    /// 源为基线时的共享锁。
    _lock: Option<FileLock>,
    /// 源为工作区时留下的记号，移除它的命令会等这个记号放开。
    reading: Option<Reading>,
}

impl Selected {
    /// 直接以 `tree` 为源。它正在被移除、或不能作为来源时返回 `None`。
    pub fn worktree(repo: &Repo, tree: &Worktree) -> Option<Self> {
        let donor = Donor::from_worktree(tree)?;
        let reading = leaving::read(repo, tree)?;
        Some(Self {
            donor,
            _lock: None,
            reading: Some(reading),
        })
    }

    /// 源工作区里的内容已经克隆完，不必再让移除它的命令等着。
    pub fn finished_reading(&mut self) {
        self.reading = None;
    }
}

/// 为目标提交选源。`dst` 用来实测能否共享存储，不会被选中；`trees` 是已经列出的工作区。
pub fn select(
    repo: &Repo,
    trees: &[Worktree],
    target: &str,
    dst: &Path,
    cfg: &Config,
    want_caches: bool,
) -> Option<Selected> {
    let excluded = canonical(dst);
    let mut trees: Vec<(&Worktree, Donor)> = trees
        .iter()
        .filter_map(|w| Some((w, Donor::from_worktree(w)?)))
        .filter(|(_, d)| d.index.is_file() && canonical(&d.root) != excluded)
        .collect();
    // 稳定排序：与目标提交一致的在前，其余保持 git 的列出顺序（主工作区最先）。
    trees.sort_by_key(|(_, d)| d.head != target);
    // 正在被移除的工作区随时会消失，不能作为来源；其余的先留下记号，移除它们的命令
    // 会等到读完。要在查看基线之前做：移交结束后才加移除标记，所以这里看到某个工作区
    // 带着标记时，占着基线的那次移交已经结束，随后一定读得到基线。
    let mut candidates: Vec<(Donor, Option<Reading>)> = trees
        .into_iter()
        .filter_map(|(w, d)| Some((d, Some(leaving::read(repo, w)?))))
        .take(MAX_CANDIDATES)
        .collect();

    let mut lock = None;
    if cfg.warm_baseline && Baseline::current(repo).is_some() {
        lock = baseline::read_lock(repo);
        // 加锁前后可能刚好切换了一代，重新读取。
        if let (Some(_), Some(b)) = (&lock, Baseline::current(repo)) {
            candidates.insert(0, (Donor::from_baseline(repo, &b), None));
        }
    }
    candidates.truncate(MAX_CANDIDATES);
    candidates.retain(|(d, _)| d.shares_storage_with(dst));

    let heads: Vec<&str> = candidates.iter().map(|(d, _)| d.head.as_str()).collect();
    let changed = changed_paths(repo, &heads, target);
    let (_, _, (donor, reading)) = candidates
        .into_iter()
        .zip(changed)
        .filter_map(|(candidate, changed)| {
            let changed = changed?;
            let caches = if want_caches {
                cache_score(&candidate.0.root, cfg)
            } else {
                0
            };
            Some((caches, std::cmp::Reverse(changed.len()), candidate))
        })
        // 分数相同时取靠前的。
        .reduce(|a, b| if (b.0, b.1) > (a.0, a.1) { b } else { a })?;
    Some(Selected {
        _lock: lock.filter(|_| donor.is_baseline()),
        donor,
        reading,
    })
}

/// `from` 与 `to` 两个提交之间内容不同的路径；有对象缺失（例如已被回收）时为 `None`。
pub fn changed_between(repo: &Repo, from: &str, to: &str) -> Option<Vec<PathBuf>> {
    let list = changed_paths(repo, &[from], to).pop()??;
    Some(list.iter().map(|rel| local_path(rel)).collect())
}

/// 各个提交与 `target` 之间不同的路径；对象缺失（例如已被回收）的为 `None`。
/// 无论有多少个提交，最多启动两个 git 进程。
fn changed_paths(repo: &Repo, commits: &[&str], target: &str) -> Vec<Option<Vec<Vec<u8>>>> {
    let mut known: HashMap<&str, Option<Vec<Vec<u8>>>> = HashMap::new();
    known.insert(target, Some(Vec::new()));
    let mut others: Vec<&str> = commits.iter().copied().filter(|c| *c != target).collect();
    others.sort_unstable();
    others.dedup();
    if !others.is_empty() {
        let lists = compare_trees(repo, &others, target).unwrap_or_default();
        known.extend(lists.into_iter().map(|(c, list)| (c, Some(list))));
    }
    commits
        .iter()
        .map(|c| known.get(c).cloned().flatten())
        .collect()
}

type Changes<'a> = Vec<(&'a str, Vec<Vec<u8>>)>;

fn compare_trees<'a>(
    repo: &Repo,
    commits: &[&'a str],
    target: &str,
) -> anyhow::Result<Changes<'a>> {
    let input: String = commits
        .iter()
        .chain([&target])
        .map(|c| format!("{c}^{{tree}}\n"))
        .collect();
    let out = pipe(
        repo.git_cmd()
            .args(["cat-file", "--batch-check=%(objectname)"]),
        input.into_bytes(),
        &[0],
    )?;
    let out = String::from_utf8_lossy(&out);
    let trees: Vec<&str> = out.lines().collect();
    let Some((goal, trees)) = trees.split_last().filter(|(g, _)| !g.contains(' ')) else {
        return Ok(Vec::new());
    };
    // 缺失的对象输出为“名称 missing”。
    let pairs: Vec<(&str, String)> = commits
        .iter()
        .zip(trees)
        .filter(|(_, tree)| !tree.contains(' '))
        .map(|(c, tree)| (*c, format!("{tree} {goal}\n")))
        .collect();
    let input: String = pairs.iter().map(|(_, line)| line.as_str()).collect();
    let out = pipe(
        repo.git_cmd().args([
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--stdin",
        ]),
        input.into_bytes(),
        &[0],
    )?;
    // 每一对先原样输出查询行，随后是以 NUL 结尾的路径。
    let mut rest = out.as_slice();
    let mut lists = Vec::new();
    for (i, (commit, line)) in pairs.iter().enumerate() {
        rest = rest
            .strip_prefix(line.as_bytes())
            .ok_or_else(|| anyhow::anyhow!("unexpected output from git diff-tree"))?;
        let next = pairs.get(i + 1).map(|(_, line)| line.as_bytes());
        let mut list = Vec::new();
        while !rest.is_empty() && !next.is_some_and(|n| rest.starts_with(n)) {
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            list.push(rest[..end].to_vec());
            rest = rest.get(end + 1..).unwrap_or_default();
        }
        lists.push((*commit, list));
    }
    Ok(lists)
}

/// 单个文件形式的本地配置取自哪个工作区；没有合适的来源时不带入。
///
/// `here` 是用户执行命令时所在的目录，不清楚时为 `None`。
pub fn local_root(
    trees: &[Worktree],
    cfg: &Config,
    dst: &Path,
    here: Option<&Path>,
) -> Option<PathBuf> {
    let dst = canonical(dst);
    let usable = |w: &&Worktree| !w.bare && canonical(&w.root) != dst;
    let main = trees.first().filter(usable).map(|w| w.root.clone());
    let current = || {
        let here = canonical(here?);
        trees
            .iter()
            .filter(usable)
            .filter(|w| here.starts_with(canonical(&w.root)))
            .max_by_key(|w| w.root.as_os_str().len())
            .map(|w| w.root.clone())
    };
    match cfg.local_from {
        LocalFrom::Main => main.or_else(current),
        LocalFrom::Current => current().or_else(|| {
            let main = main?;
            crate::ui::warn(&tr!(
                "无法确定命令在哪个工作区执行，本地配置改为取自主工作区 {}",
                "could not tell which worktree the command ran in, so local config comes from the main worktree {}",
                main.display()
            ));
            Some(main)
        }),
    }
}

/// 粗略评估某个工作区拥有多少可复用的缓存目录。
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
            if !is_dir {
                continue;
            }
            if wanted(&child, cfg) {
                score += 1;
            } else if depth > 0 && !name.starts_with('.') {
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
