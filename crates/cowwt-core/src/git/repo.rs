//! 仓库与 worktree 的发现。

use super::cmd::{capture, capture_text, offline, succeeds, Git};
use super::index::HashKind;
use crate::fs::canonical;
use crate::lock::{Attempt, FileLock, Patience, Share};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

/// 登记一个工作区只需几十毫秒；等得更久说明对方不正常，此时按原生 git 的行为继续。
pub const REGISTRY_WAIT: Duration = Duration::from_secs(10);

/// 等过一次、没有等到的登记锁。一条命令要用到它好几次，不能每次都从头等起。
static STUCK: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

#[derive(Debug, Clone)]
pub struct Worktree {
    pub root: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
}

impl Worktree {
    /// 该 worktree 私有的 git 目录（索引所在处）。
    pub fn git_dir(&self) -> Option<PathBuf> {
        resolve_git_dir(&self.root)
    }
}

/// 解析 `<root>/.git`：可能是目录，也可能是 `gitdir:` 指针文件。
pub fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    pointed_git_dir(root, root)
}

/// 读取 `at/.git` 指针文件。其中的相对路径以 `root` 为准：目录可能已被移到 `at`，
/// `root` 此刻不一定存在，因此开头的 `..` 按路径本身计算。
pub fn pointed_git_dir(at: &Path, root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(at.join(".git")).ok()?;
    let mut target = Path::new(text.strip_prefix("gitdir:")?.trim());
    let mut base = root;
    while let Ok(rest) = target.strip_prefix("..") {
        base = base.parent()?;
        target = rest;
    }
    Some(base.join(target))
}

#[derive(Debug, Clone)]
pub struct Repo {
    pub git: Git,
    pub common_dir: PathBuf,
    pub hash: HashKind,
    default_branches: OnceLock<Vec<(String, String)>>,
}

impl Repo {
    /// 在用户命令的上下文里定位仓库。没有任何提交时返回错误，由调用方转交原生 git。
    pub fn from_user_context(git: &Git) -> Result<Self> {
        let out = capture_text(git.as_user().args([
            "rev-parse",
            "--show-object-format",
            "--git-common-dir",
            "HEAD",
        ]))?;
        Self::build(git, &out, &git.effective_cwd()?)
    }

    /// 同 [`Self::from_user_context`]，但允许还没有提交。
    pub fn from_user_context_unborn(git: &Git) -> Result<Self> {
        let out = capture_text(git.as_user().args([
            "rev-parse",
            "--show-object-format",
            "--git-common-dir",
        ]))?;
        Self::build(git, &out, &git.effective_cwd()?)
    }

    /// 定位 `dir` 所在的仓库，允许还没有提交。
    pub fn at(git: &Git, dir: &Path) -> Result<Self> {
        let out = capture_text(git.at(dir).args([
            "rev-parse",
            "--show-object-format",
            "--git-common-dir",
        ]))?;
        Self::build(git, &out, dir)
    }

    fn build(git: &Git, out: &str, base: &Path) -> Result<Self> {
        let mut lines = out.lines();
        let hash = match lines.next() {
            Some("sha256") => HashKind::Sha256,
            _ => HashKind::Sha1,
        };
        let common = lines
            .next()
            .with_context(|| pick("无法定位 git 目录", "cannot locate the git directory"))?;
        Ok(Self {
            git: git.clone(),
            common_dir: canonical(&base.join(common)),
            hash,
            default_branches: OnceLock::new(),
        })
    }

    /// cowwt 在该仓库内的私有状态目录，对 git 的各种列表都不可见。
    pub fn state_dir(&self) -> PathBuf {
        self.common_dir.join("cowwt")
    }

    /// 保护 `.git/worktrees` 登记信息的锁。git 自己不加锁：登记到一半的条目会让
    /// 其他正在遍历工作区的 git 进程直接报错退出。增删登记时独占，读取时共享。
    pub fn registry_lock(&self, exclusive: bool) -> Option<FileLock> {
        let share = if exclusive {
            Share::Exclusive
        } else {
            Share::Shared
        };
        let path = self.state_dir().join("worktrees.lock");
        let stuck = || STUCK.lock().unwrap_or_else(PoisonError::into_inner);
        let patience = if stuck().as_ref().is_some_and(|all| all.contains(&path)) {
            Patience::None
        } else {
            Patience::UpTo(REGISTRY_WAIT)
        };
        match FileLock::lock(&path, share, patience) {
            Attempt::Taken(lock) => Some(lock),
            // 等得太久说明对方不正常；打不开则无从协调。都按原生 git 的方式继续。
            Attempt::Busy => {
                stuck().get_or_insert_default().insert(path);
                None
            }
            Attempt::Unopenable(_) => None,
        }
    }

    /// 等待正在进行的登记完成，但不占用锁。
    pub fn await_registrations(&self) {
        drop(self.registry_lock(false));
    }

    /// 已经登记完整、其他 git 进程可以安全读取的条目，以及各自的登记时间。
    pub fn registered(&self) -> BTreeMap<OsString, SystemTime> {
        let filled = |path: PathBuf| path.metadata().ok().filter(|m| m.len() > 0);
        std::fs::read_dir(self.common_dir.join("worktrees"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                filled(entry.path().join("HEAD"))?;
                let common = filled(entry.path().join("commondir"))?;
                Some((entry.file_name(), common.modified().ok()?))
            })
            .collect()
    }

    /// 以公共 git 目录为上下文执行命令，不依赖任何具体 worktree，也不联网。
    pub fn git_cmd(&self) -> std::process::Command {
        let mut cmd = self.online();
        offline(&mut cmd);
        cmd
    }

    /// 同 [`Self::git_cmd`]，用于用户要求的联网操作。
    pub fn online(&self) -> std::process::Command {
        let mut cmd = self.git.at(&self.common_dir);
        cmd.env("GIT_DIR", &self.common_dir);
        cmd
    }

    /// 全部仍然存在的 worktree，主工作区在最前。
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let guard = self.registry_lock(false);
        let out = capture(self.git_cmd().args(["worktree", "list", "--porcelain"]))?;
        drop(guard);
        Ok(parse_worktrees(&String::from_utf8_lossy(&out))
            .into_iter()
            .filter(|w| w.bare || w.root.join(".git").exists())
            .collect())
    }

    /// 主工作区根目录；裸仓库没有。
    pub fn main_root(&self) -> Option<PathBuf> {
        self.worktrees()
            .ok()?
            .into_iter()
            .next()
            .filter(|w| !w.bare)
            .map(|w| w.root)
    }

    /// 默认分支与它此刻的提交：优先远端 HEAD，其次常见的本地分支名。一条命令里只查一次。
    pub fn default_branches(&self) -> &[(String, String)] {
        self.default_branches.get_or_init(|| {
            let mut names = Vec::new();
            if let Ok(name) = capture_text(self.git_cmd().args([
                "symbolic-ref",
                "-q",
                "refs/remotes/origin/HEAD",
            ])) {
                if let Some(short) = name.strip_prefix("refs/remotes/origin/") {
                    names.push(format!("refs/heads/{short}"));
                }
                names.push(name);
            } else {
                names.extend(["refs/heads/main", "refs/heads/master"].map(String::from));
            }
            let found = names.into_iter().filter_map(|name| {
                let commit = self.commit(&name)?;
                Some((name, commit))
            });
            found.collect()
        })
    }

    /// 默认分支当前的提交。远端的优先；本地的已经包含它时用本地的，那是合并之后还没有
    /// 推送。两边各有新提交时分不清哪边算数，仍用远端的。
    pub fn default_commit(&self) -> Option<&str> {
        let all = self.default_branches();
        let (_, last) = all.last()?;
        let ahead = all.iter().map(|(_, commit)| commit);
        let mut ahead = ahead.filter(|commit| *commit != last);
        let ahead = ahead.find(|commit| self.is_ancestor(last, commit));
        Some(ahead.unwrap_or(last))
    }

    /// `commit` 已经包含在 `of` 里。
    pub fn is_ancestor(&self, commit: &str, of: &str) -> bool {
        let mut cmd = self.git_cmd();
        succeeds(cmd.args(["merge-base", "--is-ancestor", commit, of]))
    }

    pub fn commit(&self, rev: &str) -> Option<String> {
        capture_text(
            self.git_cmd()
                .args(["rev-parse", "-q", "--verify"])
                .arg(format!("{rev}^{{commit}}")),
        )
        .ok()
        .filter(|s| !s.is_empty())
    }
}

fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut out: Vec<Worktree> = Vec::new();
    for line in text.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        if key == "worktree" {
            out.push(Worktree {
                root: PathBuf::from(value),
                head: None,
                branch: None,
                bare: false,
            });
            continue;
        }
        let Some(current) = out.last_mut() else {
            continue;
        };
        match key {
            "HEAD" => current.head = Some(value.to_owned()),
            "branch" => current.branch = Some(value.to_owned()),
            "bare" => current.bare = true,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_listing() {
        let list = parse_worktrees(
            "worktree /a b\nHEAD 1\nbranch refs/heads/x\n\nworktree /c\nbare\n\nworktree /d\nHEAD 2\ndetached\n",
        );
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].root, Path::new("/a b"));
        assert_eq!(list[0].branch.as_deref(), Some("refs/heads/x"));
        assert!(list[1].bare);
        assert_eq!(list[2].branch, None);
    }
}
