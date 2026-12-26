//! 创建失败或中断时撤销一切，同时保证不删除别人放进来的内容。
//!
//! 只在向目标装入内容之前使用：此时目标里只应有 git 写下的 `.git`，登记里也没有索引。执行自定义
//! 过滤器期间还会有提前装入的文件，见 [`Placed`]。出现任何别的东西，或者装入的文件被改过，
//! 都说明有人已经在使用这个工作区，整个保留。
//!
//! 分支与原生 git 一样保留：无法证明它此刻仍只属于本次操作，别人可能刚用同名分支保存了提交。

use crate::fs::{canonical, copy_dir_attrs, FileId, Kind};
use crate::git::index::Index;
use crate::git::tracked::{digest, local_path, Before};
use crate::git::{Repo, Worktree};
use crate::txn::registration::Registration;
use crate::txn::{self, Merged, Txn};
use crate::{checkpoint, interrupt, ui};
use anyhow::Result;
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 提示中最多逐个列出的条目数。
const LISTED: usize = 20;

pub struct Rollback<'a> {
    pub repo: &'a Repo,
    /// 目标目录原本就存在（git 允许使用空目录），回滚时要留着它。
    pub keep_dir: bool,
}

/// 说明有人用过这个工作区的内容。
#[derive(Default)]
struct Foreign {
    /// 相对工作区的路径。
    files: Vec<PathBuf>,
    /// 相对该工作区 git 目录的路径。
    git: Vec<PathBuf>,
}

impl Foreign {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.git.is_empty()
    }
}

/// 已经装入目标的文件，以及它们装入时的样子。
pub struct Placed {
    pub index: Index,
    pub before: Before,
    pub merged: Merged,
}

impl Placed {
    /// 去掉 `files` 中仍与装入时完全相同的文件，剩下的都属于别人。
    fn exclude_ours(&self, root: &Path, files: Vec<PathBuf>) -> Vec<PathBuf> {
        let entries = self.index.entries.iter().filter(|e| e.is_submodule());
        let submodules: HashSet<PathBuf> = entries.map(|e| local_path(&e.path)).collect();
        let is_ours = |rel: &PathBuf| {
            let path = root.join(rel);
            let Ok(now) = FileId::read(&path) else {
                return false;
            };
            // 子模块检出为空目录，里面有内容时列出的是其中的文件。
            if now.kind == Kind::Dir {
                return self.merged.made.contains(rel) || submodules.contains(rel);
            }
            // 单独改名装入的，改名更新了 ctime，要另外比较内容。
            if let Some((id, content)) = self.merged.renamed.get(rel) {
                return id.same_object(&now)
                    && id.same_except_ctime(&now)
                    && digest(&path).is_ok_and(|d| d == *content);
            }
            self.before.holds(root, rel, &now)
        };
        files.into_iter().filter(|rel| !is_ours(rel)).collect()
    }
}

impl Rollback<'_> {
    /// `placed` 是已经装入目标的文件。
    pub fn run(
        self,
        created: &Worktree,
        mine: &Registration,
        txn: Option<Txn>,
        placed: Option<Placed>,
    ) {
        let _shield = interrupt::shield();
        ui::detail(pick(
            "回滚未完成的工作区",
            "rolling back the unfinished worktree",
        ));
        if let Err(e) = self.undo(created, mine, txn, placed.as_ref()) {
            ui::warn(&tr!(
                "未能清理 {0}，已保留: {e:#}",
                "could not clean up {0}, so it was kept: {e:#}",
                created.root.display()
            ));
        }
    }

    fn undo(
        &self,
        created: &Worktree,
        mine: &Registration,
        txn: Option<Txn>,
        placed: Option<&Placed>,
    ) -> Result<()> {
        let dst = &created.root;
        let mut txn = match txn {
            Some(txn) => txn,
            None => Txn::beside(self.repo, dst)?,
        };
        let not_ours = |at: &Path| {
            ui::warn(&tr!(
                "{} 已不是本次创建的工作区，保持现状",
                "{} is no longer the worktree this command created, so it was left as it is",
                at.display()
            ));
        };
        // 已经换成别人的，就连片刻也不要移动它。
        if txn::exists(dst)? && !mine.owns(dst, dst) {
            not_ours(dst);
            txn.finish();
            return Ok(());
        }
        let Some(old) = txn.quarantine(dst)? else {
            // 目录已被别人删除或移走。登记还在原处时一并注销。
            let gone = !mine.is_ours();
            let used = self.unregister(mine, || Ok(()))?;
            txn.finish();
            if gone || !used.is_empty() {
                ui::warn(&tr!(
                    "{} 在创建期间被移走或删除，保持现状",
                    "{} was moved or removed in the meantime, so it was left as it is",
                    dst.display()
                ));
            }
            return Ok(());
        };
        // 核对与移动之间，路径上也可能刚好换成别人新建的。
        let ours = mine.owns(&old, dst);
        checkpoint::reach("rollback.quarantined");
        if !ours {
            let at = txn::put_back(self.repo, txn.id(), &old, dst)?;
            not_ours(&at);
            return Ok(());
        }
        let empty = txn.stage().join("empty");
        let found = contents(&old).and_then(|files| {
            let files = match placed {
                Some(placed) => placed.exclude_ours(&old, files),
                None => files,
            };
            if !files.is_empty() {
                return Ok(Foreign {
                    files,
                    git: Vec::new(),
                });
            }
            if self.keep_dir {
                std::fs::create_dir(&empty)?;
                copy_dir_attrs(&old, &empty)?;
            }
            Ok(Foreign {
                files,
                git: self.unregister(mine, || txn.delete_quarantined())?,
            })
        });
        // 判断不了就当作有别人的内容，放回原处。
        if !matches!(&found, Ok(f) if f.is_empty()) {
            let at = txn::put_back(self.repo, txn.id(), &old, dst)?;
            report_kept(&at, &found?);
            return Ok(());
        }
        if self.keep_dir {
            // 已被别人占用时不需要恢复。
            txn.restore(&empty, dst)?;
        }
        txn.finish();
        Ok(())
    }

    /// 没有人用过这个工作区时执行 `delete` 并注销它，否则返回说明有人用过的内容。
    ///
    /// 登记已经不是本次的时，只执行 `delete`。其他 git 进程会遍历登记信息，因此要持有登记锁。
    fn unregister(
        &self,
        mine: &Registration,
        delete: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<PathBuf>> {
        let _registry = self.repo.registry_lock(true);
        if !mine.is_ours() {
            delete()?;
            return Ok(Vec::new());
        }
        let used = mine.used(self.repo)?;
        if !used.is_empty() {
            return Ok(used);
        }
        let Some(parked) = mine.park(self.repo)? else {
            delete()?;
            return Ok(Vec::new());
        };
        // 核对与移出之间仍可能有人写入，移出之后再确认一次。
        let done = parked.changes(self.repo).and_then(|used| {
            if used.is_empty() {
                delete()?;
            }
            Ok(used)
        });
        match done {
            Ok(used) if used.is_empty() => {
                parked.delete()?;
                Ok(used)
            }
            other => {
                parked.put_back(self.repo)?;
                other
            }
        }
    }
}

/// 工作区里除了 `.git` 以外的全部内容，目录只在为空时列出。
fn contents(root: &Path) -> Result<Vec<PathBuf>> {
    fn visit(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        let before = out.len();
        for entry in std::fs::read_dir(root.join(rel))? {
            let entry = entry?;
            let child = rel.join(entry.file_name());
            if child == Path::new(".git") {
                continue;
            }
            // 读不了的目录也要列出来。
            if !entry.file_type()?.is_dir() || visit(root, &child, out).is_err() {
                out.push(child);
            }
        }
        if out.len() == before && !rel.as_os_str().is_empty() {
            out.push(rel.to_path_buf());
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(root, Path::new(""), &mut out)?;
    out.sort();
    Ok(out)
}

fn listing(files: &[PathBuf]) -> String {
    let mut list: String = files
        .iter()
        .take(LISTED)
        .map(|p| format!("\n  {}", p.display()))
        .collect();
    if files.len() > LISTED {
        list += &tr!(
            "\n  以及另外 {} 个",
            "\n  and {} more",
            files.len() - LISTED
        );
    }
    list
}

fn report_kept(at: &Path, found: &Foreign) {
    let at = canonical(at);
    let at = at.display();
    if found.files.is_empty() {
        ui::warn(&tr!(
            "没有创建完成，但有人在 {at} 中暂存、提交或做过其他 git 操作，已保留它和它的索引：{}",
            "creation did not finish, but someone staged, committed or ran other git operations in {at}, so it was kept along with its index:{}",
            listing(&found.git)
        ));
    } else {
        ui::warn(&tr!(
            "没有创建完成，但目录中有不属于本次操作的内容，已保留 {at}：{}",
            "creation did not finish, but the directory has content that cowwt did not put there, so {at} was kept:{}",
            listing(&found.files)
        ));
    }
}
