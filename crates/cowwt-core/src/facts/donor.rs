//! 来源：一个工作区，或热基线的某一代。

use super::baseline::{Generation, Record};
use crate::fs::{can_clone, FileId};
use crate::git::{Git, Repo, Worktree};
use crate::txn::registration;
use cowwt_decide::{Identity, Object};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct Donor {
    pub root: PathBuf,
    pub index: PathBuf,
    pub head: String,
    /// 私有的 git 目录：工作区的登记目录，或热基线所在的公共 git 目录。
    git_dir: PathBuf,
    is_baseline: bool,
}

fn object(id: &FileId) -> Object {
    Object {
        dev: id.dev,
        ino: id.ino,
        born: id.created,
    }
}

impl Donor {
    pub fn from_worktree(w: &Worktree) -> Option<Self> {
        if w.bare {
            return None;
        }
        let git_dir = w.git_dir()?;
        Some(Self {
            root: w.root.clone(),
            index: git_dir.join("index"),
            head: w.head.clone()?,
            git_dir,
            is_baseline: false,
        })
    }

    pub(crate) fn from_generation(repo: &Repo, at: &Generation, record: &Record) -> Self {
        Self {
            root: at.tree(),
            index: at.index(),
            head: record.commit.clone(),
            git_dir: repo.common_dir.clone(),
            is_baseline: true,
        }
    }

    pub fn is_baseline(&self) -> bool {
        self.is_baseline
    }

    /// 工作区私有的 git 目录。
    pub(super) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// 在该源的上下文里执行 git，使用指定的索引文件。
    pub fn git(&self, git: &Git, index: &Path) -> Command {
        if self.is_baseline {
            return git.detached(&self.git_dir, &self.root, index);
        }
        let mut cmd = git.at(&self.root);
        cmd.env("GIT_INDEX_FILE", index);
        cmd
    }

    /// 用来实测克隆能力的样本文件，必须与工作区内容同卷。
    fn sample(&self) -> PathBuf {
        if self.is_baseline {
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
        let own = self.index.parent().map(|dir| dir.join("config.worktree"));
        own.is_some_and(|file| checkout_config_in(&file))
    }

    pub fn shares_storage_with(&self, dst_dir: &Path) -> bool {
        can_clone(&self.sample(), dst_dir)
    }

    /// 此刻原处的身份。读不出来说明已经不在了。
    pub(crate) fn identity(&self) -> Option<Identity> {
        let registration = object(&FileId::read(&self.git_dir).ok()?);
        // 主工作区没有登记，它的 git 目录里也没有这个文件。
        let written = || {
            let id = FileId::read(&self.git_dir.join("commondir")).ok()?;
            Some((object(&id), id.mtime))
        };
        Some(Identity {
            root: object(&FileId::read(&self.root).ok()?),
            registration,
            written: if registration.born == 0 {
                written()
            } else {
                None
            },
        })
    }

    /// 登记目录里有移除标记。
    pub(crate) fn is_marked(&self) -> bool {
        !self.is_baseline && registration::is_marked(&self.git_dir)
    }
}

pub(crate) fn checkout_config_in(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| {
        let t = t.to_ascii_lowercase();
        ["autocrlf", "eol", "filter", "sparse", "symlinks"]
            .iter()
            .any(|k| t.contains(k))
    })
}
