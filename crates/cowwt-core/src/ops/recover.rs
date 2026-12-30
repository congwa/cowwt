//! 未收尾的事务与保留区。

use crate::capture::source;
use crate::evidence::{self, Rules, Verdict, Workspace};
use crate::facts::Donor;
use crate::fs::{canonical, unique_sibling};
use crate::git::tracked::local_path;
use crate::git::{Repo, Worktree};
use crate::txn;
use anyhow::{anyhow, Context, Result};
use cowwt_git_shim::lang::pick;
use std::path::PathBuf;

pub use crate::txn::recovered::{discard, list, restore, Kept};
pub use crate::txn::{abandoned, recover_abandoned, tidy};

/// 只读检查：索引认为没有改动、实际内容却不同的文件。
///
/// 旧版本可能留下这样的文件，`git status` 看不出来。
pub fn silently_changed(repo: &Repo, tree: &Worktree) -> Result<Vec<PathBuf>> {
    let donor = Donor::from_worktree(tree).with_context(|| {
        pick(
            "该工作区没有可用的索引",
            "this worktree has no usable index",
        )
    })?;
    let git_dir = tree.git_dir().unwrap_or_else(|| repo.common_dir.clone());
    let state = repo.state_dir();
    let scan = source::list(&repo.git, &donor, repo.hash, None, &state)?;
    // 少看一个目录就可能漏掉这样的文件，不能当作检查通过。不受跟踪的挂载点（例如叠加挂载的
    // 缓存）里没有要检查的文件。
    let scan = scan
        .complete(|scan, gap| scan.tracks(&gap.rel))
        .map_err(|gap| anyhow!("{}", donor.root.join(gap.rel).display()).context(gap.why))?;
    let rules = Rules::read(
        repo.git.at(&tree.root),
        &repo.common_dir,
        &canonical(&tree.root),
        &tree.root,
        scan.index(),
    )?;
    let scratch = unique_sibling(&state.join("audit"));
    let workspace = Workspace::new(&repo.git, &git_dir, scratch.clone(), scan.index(), &rules);
    let items = scan.believed_clean();
    let paths: Vec<PathBuf> = items.iter().map(|i| local_path(&i.path)).collect();
    let verdicts = evidence::check(&tree.root, &rules, &workspace, items);
    txn::discard_state(repo, &scratch)?;
    Ok(paths
        .into_iter()
        .zip(verdicts?)
        .filter(|(_, v)| *v == Verdict::Differs)
        .map(|(p, _)| p)
        .collect())
}
