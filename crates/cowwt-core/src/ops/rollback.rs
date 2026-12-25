//! 创建失败或中断时撤销一切，同时保证不删除别人放进来的内容。
//!
//! 先把目录移出原位置，再判断里面有没有不属于本次操作的内容；有就原样放回。

use super::populate::{release_overlays, CacheReport};
use crate::evidence::{self, Class, Item, Rules, Verdict, Workspace};
use crate::fs::{copy_dir_attrs, overlay, scan_tree, FileId};
use crate::git::cmd::{capture, pipe, succeeds};
use crate::git::index::Index;
use crate::git::tracked::local_path;
use crate::git::{Repo, Worktree};
use crate::txn::refs::{Before, Undone};
use crate::txn::{self, Txn};
use crate::{checkpoint, interrupt, ui};
use anyhow::Result;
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
    pub caches: CacheReport,
}

impl Rollback<'_> {
    pub fn run(self, created: &Worktree, txn: Option<Txn>, manifest: &Manifest) {
        let _shield = interrupt::shield();
        ui::detail(pick(
            "回滚未完成的工作区",
            "rolling back the unfinished worktree",
        ));
        if let Err(e) = self.undo(created, txn, manifest) {
            ui::warn(&tr!(
                "未能清理 {0}，已保留: {e:#}",
                "could not clean up {0}, so it was kept: {e:#}",
                created.root.display()
            ));
        }
    }

    fn undo(&self, created: &Worktree, txn: Option<Txn>, manifest: &Manifest) -> Result<()> {
        let dst = &created.root;
        let mut txn = match txn {
            Some(txn) => txn,
            None => Txn::beside(self.repo, dst)?,
        };
        // 挂载点无法随目录改名，先单独检查可写层。
        let foreign = foreign_in_overlays(self.repo, dst, manifest)?;
        if !foreign.is_empty() {
            report_kept(dst, &foreign);
            return Ok(());
        }
        release_overlays(self.repo, |m| m.worktree == *dst)?;

        let old = txn.quarantine(dst)?;
        checkpoint::reach("rollback.quarantined");
        let commit = created.head.as_deref().unwrap_or_default();
        // 判断不了就当作有外部内容，放回原处。
        let foreign = foreign_files(self.repo, commit, &old, txn.stage(), manifest);
        if !matches!(&foreign, Ok(list) if list.is_empty()) {
            let at = txn::put_back(self.repo, txn.id(), &old, dst)?;
            report_kept(&at, &foreign?);
            return Ok(());
        }
        if self.keep_dir && std::fs::create_dir(dst).is_ok() {
            copy_dir_attrs(&old, dst)?;
        }
        txn.delete_quarantined()?;
        txn.finish();

        // 注销工作区与删除分支都会遍历登记信息。
        let registry = self.repo.registry_lock(true);
        let removed = succeeds(
            self.repo
                .git_cmd()
                .args(["worktree", "remove", "--force", "--force"])
                .arg(dst),
        );
        drop(registry);
        if !removed {
            ui::warn(&tr!(
                "未能注销工作区 {}，可稍后运行 git worktree prune",
                "could not unregister the worktree {}; run git worktree prune later",
                dst.display()
            ));
        }
        self.undo_branch(created, commit)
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

fn report_kept(at: &Path, foreign: &[PathBuf]) {
    let mut list: String = foreign
        .iter()
        .take(LISTED)
        .map(|p| format!("\n  {}", p.display()))
        .collect();
    if foreign.len() > LISTED {
        list += &tr!(
            "\n  以及另外 {} 个",
            "\n  and {} more",
            foreign.len() - LISTED
        );
    }
    ui::warn(&tr!(
        "创建失败，但目录中有不属于本次操作的内容，已保留 {}：{list}",
        "creation failed, but the directory has content that cowwt did not put there, so {} was kept:{list}",
        at.display()
    ));
}

fn foreign_in_overlays(repo: &Repo, dst: &Path, manifest: &Manifest) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for mount in overlay::load(&repo.state_dir()) {
        if mount.worktree != *dst {
            continue;
        }
        let rel = mount.target.strip_prefix(dst).unwrap_or(&mount.target);
        let known = manifest.caches.dirs.iter().find(|(r, _)| r == rel);
        let upper = scan_tree(&mount.layer.join("upper"), &|_| false)?;
        let new = upper.files.into_iter().chain(upper.dirs);
        let new = new.filter(|p| !known.is_some_and(|(_, entries)| entries.contains(p)));
        out.extend(new.map(|p| rel.join(p)));
    }
    Ok(out)
}

/// 目录中不属于本次操作的内容，路径相对 `root`。
fn foreign_files(
    repo: &Repo,
    commit: &str,
    root: &Path,
    scratch: &Path,
    manifest: &Manifest,
) -> Result<Vec<PathBuf>> {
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
    let mut foreign = Vec::new();
    let mut doubtful = Vec::new();
    let in_cache = |rel: &Path| {
        manifest.caches.dirs.iter().any(|(dir, entries)| {
            rel.strip_prefix(dir)
                .is_ok_and(|inner| inner.as_os_str().is_empty() || entries.contains(inner))
        })
    };
    let links = scan.links.into_iter().map(|(rel, _)| {
        let id = FileId::read(&root.join(&rel));
        (rel, id.ok())
    });
    let files = scan.files.into_iter().zip(scan.ids.into_iter().map(Some));
    for (rel, id) in files.chain(links) {
        let ours = in_cache(&rel)
            || id.is_some()
                && [
                    manifest.adopted.get(&rel),
                    manifest.caches.singles.get(&rel),
                ]
                .contains(&id.as_ref());
        match (ours, tracked.get(&rel), id) {
            (true, ..) => {}
            (false, Some(&i), Some(id)) => doubtful.push((
                rel,
                Item {
                    path: index.entries[i].path.clone(),
                    oid: index.oid(i).to_vec(),
                    id,
                },
            )),
            _ => foreign.push(rel),
        }
    }
    foreign.extend(not_checked_out_by_git(
        repo,
        root,
        scratch,
        &index,
        &index_file,
        doubtful,
    )?);

    // 别人建立的空目录同样要保留。
    let mut expected: HashSet<&Path> = HashSet::new();
    let known = tracked.keys().chain(manifest.caches.singles.keys());
    for path in known.chain(manifest.caches.dirs.iter().map(|(dir, _)| dir)) {
        expected.extend(path.ancestors());
    }
    let strange: Vec<PathBuf> = scan
        .dirs
        .into_iter()
        .filter(|d| !expected.contains(d.as_path()) && !in_cache(d))
        .filter(|d| !foreign.iter().any(|f| f.starts_with(d)))
        .collect();
    foreign.extend(strange);
    foreign.sort();
    Ok(foreign)
}

/// 被跟踪的路径上，内容既不是检出结果、也不是检出到一半的产物的文件。
fn not_checked_out_by_git(
    repo: &Repo,
    root: &Path,
    scratch: &Path,
    index: &Index,
    index_file: &Path,
    list: Vec<(PathBuf, Item)>,
) -> Result<Vec<PathBuf>> {
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let git = &repo.git;
    let rules = Rules::read(repo.git_cmd(), &repo.common_dir, root, index)?;
    let workspace = Workspace::new(git, &repo.common_dir, scratch.join("rules"), index);
    let (paths, items): (Vec<PathBuf>, Vec<Item>) = list.into_iter().unzip();
    let verdicts = evidence::check(root, &rules, &workspace, items.clone())?;
    let mut out = Vec::new();
    for ((rel, item), verdict) in paths.into_iter().zip(items).zip(verdicts) {
        // git 先建立空文件再写入内容。
        if verdict == Verdict::Same || item.id.size == 0 {
            continue;
        }
        let class = rules.classify(&workspace, &[&item.path])?[0];
        let oid = evidence::hex(&item.oid);
        let mine = std::fs::read(root.join(&rel))?;
        let ours = match class {
            Class::Raw | Class::Converted => {
                let mut cmd = workspace.git()?;
                cmd.args(["cat-file", "--filters", "--path"]);
                capture(cmd.arg(local_path(&item.path)).arg(&oid))
                    .is_ok_and(|full| full.starts_with(&mine))
            }
            // 不再执行一次检出过滤器：它可能很慢或需要联网。反向转换只读取本地内容。
            Class::Lfs | Class::Custom => {
                let mut cmd = git.detached(&repo.common_dir, root, index_file);
                let mut input = item.path.clone();
                input.push(b'\n');
                pipe(cmd.args(["hash-object", "--stdin-paths"]), input, &[0])
                    .is_ok_and(|got| got.trim_ascii_end() == oid.as_bytes())
            }
        };
        if !ours {
            out.push(rel);
        }
    }
    Ok(out)
}
