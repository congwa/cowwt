//! 创建失败或中断时撤销一切，同时保证不删除别人放进来的内容。
//!
//! 先把目录移出原位置，再判断里面有没有不属于本次操作的内容；有就原样放回。

use super::populate::CacheReport;
use crate::evidence::{self, Class, Item, Rules, Verdict, Workspace};
use crate::fs::{copy_dir_attrs, scan_tree, FileId};
use crate::git::cmd::{capture, pipe};
use crate::git::index::Index;
use crate::git::tracked::local_path;
use crate::git::{Repo, Worktree};
use crate::txn::refs::{Before, Undone};
use crate::txn::registration::Registration;
use crate::txn::{self, recovered, Txn};
use crate::{checkpoint, interrupt, ui};
use anyhow::{Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 提示中最多逐个列出的文件数。
const LISTED: usize = 20;

pub struct Rollback<'a> {
    pub repo: &'a Repo,
    /// 本次可能新建或重置的分支。
    pub branch: Option<Before>,
    /// 用户使用了 `-B`。
    pub reset_branch: bool,
    /// 目标目录原本就存在（git 允许使用空目录），回滚时要留着它。
    pub keep_dir: bool,
}

/// 本次操作装进目标目录的内容。
#[derive(Default)]
pub struct Manifest {
    pub adopted: HashMap<PathBuf, FileId>,
    /// git 已经成功写完全部文件，此后不会再有写到一半的。
    pub checked_out: bool,
    pub caches: CacheReport,
}

/// 目录中不能确定属于本次操作的内容，路径相对目录本身。
#[derive(Default)]
struct Strange {
    /// 确定不是本次操作写入的，整个目录都要保留。
    foreign: Vec<PathBuf>,
    /// 可能是 git 写到一半的，也可能是用户清空或截短的。
    doubtful: Vec<PathBuf>,
}

impl Rollback<'_> {
    /// `mine` 是本次创建的登记；没能取得时无法证明归属，什么都不动。
    pub fn run(
        self,
        created: &Worktree,
        mine: Option<&Registration>,
        txn: Option<Txn>,
        manifest: &Manifest,
    ) {
        let _shield = interrupt::shield();
        ui::detail(pick(
            "回滚未完成的工作区",
            "rolling back the unfinished worktree",
        ));
        if let Err(e) = self.undo(created, mine, txn, manifest) {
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
        mine: Option<&Registration>,
        txn: Option<Txn>,
        manifest: &Manifest,
    ) -> Result<()> {
        let dst = &created.root;
        let mine = mine.with_context(|| {
            pick(
                "无法确认它是不是本次创建的",
                "cannot tell whether this command created it",
            )
        })?;
        let mut txn = match txn {
            Some(txn) => txn,
            None => Txn::beside(self.repo, dst)?,
        };
        let commit = created.head.as_deref().unwrap_or_default();
        // 目录已被别人删除时，只需要注销登记。
        if let Some(old) = txn.quarantine(dst)? {
            checkpoint::reach("rollback.quarantined");
            // 原来的工作区可能已被删除，路径上是别人新建的。
            if !mine.owns(&old, dst) {
                let at = txn::put_back(self.repo, txn.id(), &old, dst)?;
                ui::warn(&tr!(
                    "{} 已不是本次创建的工作区，保持现状",
                    "{} is no longer the worktree this command created, so it was left as it is",
                    at.display()
                ));
                return Ok(());
            }
            // 判断不了就当作有外部内容，放回原处。
            let strange = strange_files(self.repo, commit, &old, txn.stage(), manifest);
            if !matches!(&strange, Ok(s) if s.foreign.is_empty()) {
                let at = txn::put_back(self.repo, txn.id(), &old, dst)?;
                if at != *dst {
                    // 原位置已被别人占用，登记指向的不再是这个目录。
                    self.unregister(mine);
                }
                report_kept(&at, &strange?.foreign);
                return Ok(());
            }
            let doubtful = strange?.doubtful;
            for rel in &doubtful {
                recovered::keep(self.repo, txn.id(), dst, rel, &old.join(rel))?;
            }
            if !doubtful.is_empty() {
                report_doubtful(&doubtful);
            }
            let empty = txn.stage().join("empty");
            if self.keep_dir {
                std::fs::create_dir(&empty)?;
                copy_dir_attrs(&old, &empty)?;
            }
            txn.delete_quarantined()?;
            self.unregister(mine);
            if self.keep_dir {
                // 已被别人占用时不需要恢复。
                txn.install(&empty, dst)?;
            }
        } else {
            self.unregister(mine);
        }
        txn.finish();
        self.undo_branch(created, commit)
    }

    /// 注销工作区与删除分支都会遍历登记信息，因此要持有登记锁。
    fn unregister(&self, mine: &Registration) {
        let _registry = self.repo.registry_lock(true);
        if let Err(e) = mine.remove(self.repo) {
            ui::warn(&tr!(
                "未能注销工作区，可稍后运行 git worktree prune: {e:#}",
                "could not unregister the worktree; run git worktree prune later: {e:#}"
            ));
        }
    }

    fn undo_branch(&self, created: &Worktree, commit: &str) -> Result<()> {
        let (Some(before), Some(branch)) = (&self.branch, &created.branch) else {
            return Ok(());
        };
        if before.undo(self.repo, branch, commit, self.reset_branch)? == Undone::Kept {
            ui::warn(&tr!(
                "分支 {} 已被其他进程更新或使用，保持现状",
                "branch {} was updated or is used by another process, so it was left as it is",
                before.branch()
            ));
        }
        Ok(())
    }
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

fn report_kept(at: &Path, foreign: &[PathBuf]) {
    ui::warn(&tr!(
        "创建失败，但目录中有不属于本次操作的内容，已保留 {}：{}",
        "creation failed, but the directory has content that cowwt did not put there, so {} was kept:{}",
        at.display(),
        listing(foreign)
    ));
}

fn report_doubtful(files: &[PathBuf]) {
    ui::warn(&tr!(
        "检出中途停止，以下文件可能只写了一半，也可能刚被改过，已移入保留区，可用 cowwt recover list 查看：{}",
        "checkout stopped halfway. These files may be half-written or may have just been edited, so they were kept; run cowwt recover list to see them:{}",
        listing(files)
    ));
}

fn strange_files(
    repo: &Repo,
    commit: &str,
    root: &Path,
    scratch: &Path,
    manifest: &Manifest,
) -> Result<Strange> {
    let index_file = scratch.join("target-index");
    let mut read_tree = repo.git_cmd();
    read_tree.env("GIT_INDEX_FILE", &index_file);
    capture(read_tree.args(["read-tree", commit]))?;
    let index = Index::parse(std::fs::read(&index_file)?, repo.hash)?;
    let tracked: HashMap<PathBuf, usize> = index
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| (local_path(&e.path), i))
        .collect();

    let scan = scan_tree(root, &|rel| rel == Path::new(".git"))?;
    let mut out = Strange::default();
    let mut unknown = Vec::new();
    let links = scan.links.into_iter().map(|(rel, _)| {
        let id = FileId::read(&root.join(&rel));
        (rel, id.ok())
    });
    let files = scan.files.into_iter().zip(scan.ids.into_iter().map(Some));
    for (rel, id) in files.chain(links) {
        let ours = id.is_some() && manifest.adopted.get(&rel) == id.as_ref();
        match (ours, tracked.get(&rel), id) {
            (true, ..) => {}
            (false, Some(&i), Some(id)) => unknown.push((
                rel,
                Item {
                    path: index.entries[i].path.clone(),
                    oid: index.oid(i).to_vec(),
                    id,
                },
            )),
            _ => out.foreign.push(rel),
        }
    }
    compare_with_checkout(repo, root, scratch, &index, &index_file, unknown, &mut out)?;
    if manifest.checked_out {
        out.foreign.append(&mut out.doubtful);
    }

    // 别人建立的空目录同样要保留。
    let mut expected: HashSet<&Path> = HashSet::new();
    for path in tracked.keys() {
        expected.extend(path.ancestors());
    }
    let strange: Vec<PathBuf> = scan
        .dirs
        .into_iter()
        .filter(|d| !expected.contains(d.as_path()))
        .filter(|d| !out.foreign.iter().any(|f| f.starts_with(d)))
        .collect();
    out.foreign.extend(strange);
    out.foreign.sort();
    Ok(out)
}

/// 核对被跟踪路径上的文件。只有完整等于检出结果的才算本次写入的。
fn compare_with_checkout(
    repo: &Repo,
    root: &Path,
    scratch: &Path,
    index: &Index,
    index_file: &Path,
    list: Vec<(PathBuf, Item)>,
    out: &mut Strange,
) -> Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    let git = &repo.git;
    let rules = Rules::read(repo.git_cmd(), &repo.common_dir, root, index)?;
    let workspace = Workspace::new(git, &repo.common_dir, scratch.join("rules"), index);
    let (paths, items): (Vec<PathBuf>, Vec<Item>) = list.into_iter().unzip();
    let verdicts = evidence::check(root, &rules, &workspace, items.clone())?;
    for ((rel, item), verdict) in paths.into_iter().zip(items).zip(verdicts) {
        if verdict == Verdict::Same {
            continue;
        }
        // git 先建立空文件再写入内容。
        if item.id.size == 0 {
            out.doubtful.push(rel);
            continue;
        }
        let class = rules.classify(&workspace, &[&item.path])?[0];
        let oid = evidence::hex(&item.oid);
        match class {
            Class::Raw | Class::Converted => {
                let mine = std::fs::read(root.join(&rel))?;
                let mut cmd = workspace.git()?;
                cmd.args(["cat-file", "--filters", "--path"]);
                match capture(cmd.arg(local_path(&item.path)).arg(&oid)) {
                    Ok(full) if full == mine => {}
                    Ok(full) if full.starts_with(&mine) => out.doubtful.push(rel),
                    _ => out.foreign.push(rel),
                }
            }
            // 不再执行一次检出过滤器：它可能很慢或需要联网。反向转换只读取本地内容。
            Class::Lfs | Class::Custom => {
                let mut cmd = git.detached(&repo.common_dir, root, index_file);
                let mut input = item.path.clone();
                input.push(b'\n');
                let clean = pipe(cmd.args(["hash-object", "--stdin-paths"]), input, &[0])
                    .is_ok_and(|got| got.trim_ascii_end() == oid.as_bytes());
                if !clean {
                    out.foreign.push(rel);
                }
            }
        }
    }
    Ok(())
}
