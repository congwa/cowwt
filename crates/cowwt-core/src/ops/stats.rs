//! 统计各工作区的逻辑大小与共享情况。

use crate::fs::{first_extent, pool, scan_tree};
use crate::git::baseline::Baseline;
use crate::git::Repo;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Usage {
    pub root: PathBuf,
    pub baseline: bool,
    pub files: u64,
    pub logical: u64,
    /// 与列表中更靠前的目录共享存储的字节数。
    pub shared: u64,
}

/// 当前平台能否查询物理位置。
pub fn measurable() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

/// 共享量按文件首个数据块判断：克隆后又被部分改写的文件可能略有误差。
pub fn collect(repo: &Repo) -> Result<Vec<Usage>> {
    let roots: Vec<PathBuf> = repo
        .worktrees()?
        .into_iter()
        .filter(|w| !w.bare)
        .map(|w| w.root)
        .collect();
    let mut targets: Vec<(PathBuf, bool)> = roots.iter().map(|r| (r.clone(), false)).collect();
    if let Some(b) = Baseline::current(repo) {
        targets.insert(targets.len().min(1), (b.tree(repo), true));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (root, baseline) in targets {
        let skip = |rel: &Path| rel == Path::new(".git") || roots.contains(&root.join(rel));
        let scan = scan_tree(&root, &skip)?;
        let facts: Vec<(u64, Option<u64>)> = pool().install(|| {
            scan.files
                .par_iter()
                .filter_map(|rel| {
                    let path = root.join(rel);
                    let len = path.symlink_metadata().ok()?.len();
                    Some((len, first_extent(&path).ok().flatten()))
                })
                .collect()
        });
        let mut usage = Usage {
            root,
            baseline,
            files: facts.len() as u64,
            logical: 0,
            shared: 0,
        };
        let mut own = Vec::new();
        for (len, extent) in facts {
            usage.logical += len;
            if let Some(at) = extent {
                if seen.contains(&at) {
                    usage.shared += len;
                } else {
                    own.push(at);
                }
            }
        }
        seen.extend(own);
        out.push(usage);
    }
    Ok(out)
}
