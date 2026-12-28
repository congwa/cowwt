//! 目标提交的忽略规则：不写出源码也能知道一项缓存放不放得进去。
//!
//! 在临时目录里建立目标提交的索引，只写出其中的 `.gitignore`。3 万个文件的仓库里约需
//! 0.08 秒，而写出全部源码要约 2 秒。

use super::fit::Judge;
use crate::config::Config;
use crate::fs::unique_sibling;
use crate::git::cmd::{capture, pipe};
use crate::git::index::Index;
use crate::git::Repo;
use crate::txn;
use anyhow::Result;
use cowwt_decide::Fit;
use std::path::PathBuf;

/// 离开作用域时删除临时目录。
struct Scratch<'a> {
    repo: &'a Repo,
    dir: PathBuf,
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = txn::discard_state(self.repo, &self.dir);
    }
}

pub(crate) fn fits_at_commit(
    repo: &Repo,
    cfg: &Config,
    commit: &str,
    items: &[(PathBuf, bool)],
) -> Result<Vec<Fit>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let dir = unique_sibling(&repo.state_dir().join("rules"));
    let scratch = Scratch { repo, dir };
    let (tree, file) = (scratch.dir.join("tree"), scratch.dir.join("index"));
    std::fs::create_dir_all(&tree)?;
    let git = || {
        let mut cmd = repo.git.detached(&repo.common_dir, &tree, &file);
        // 主工作区的稀疏规则不适用于这里；其余几种格式与具体的目录绑定，读不懂。
        for item in [
            "core.sparseCheckout=false",
            "index.sparse=false",
            "core.splitIndex=false",
            "core.untrackedCache=false",
            "core.fsmonitor=false",
        ] {
            cmd.args(["-c", item]);
        }
        cmd
    };
    capture(git().args(["read-tree", commit]))?;
    let index = Index::parse(std::fs::read(&file)?, repo.hash)?;
    let mut files = Vec::new();
    for entry in &index.entries {
        if entry.path == b".gitignore" || entry.path.ends_with(b"/.gitignore") {
            files.extend_from_slice(&entry.path);
            files.push(0);
        }
    }
    if !files.is_empty() {
        pipe(git().args(["checkout-index", "-z", "--stdin"]), files, &[0])?;
    }
    let judge = Judge {
        ask: &git,
        index: &index,
        present: None,
        cfg,
    };
    judge.fits(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use std::path::Path;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.current_dir(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        let done = cmd.args(args).output().unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    }

    #[test]
    fn answers_for_every_kind_of_place() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &crate::fs::canonical(tmp.path());
        let write = |rel: &str, text: &str| {
            let at = root.join(rel);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        };
        git(root, &["init", "-q"]);
        write(
            ".gitignore",
            "node_modules/\npartly/target/*\n!partly/target/keep\nused/target/\n",
        );
        write("inner/.gitignore", "target\n");
        write("partly/file", "");
        write("file", "");
        write("web/target/file", "");
        write("deep/config/file", "");
        git(root, &["add", "-A"]);
        let link = format!("160000,{},module", "1".repeat(40));
        git(root, &["update-index", "--add", "--cacheinfo", &link]);
        git(root, &["commit", "-qm", "x"]);

        let repo = Repo::at(&Git::discover(&[]).unwrap(), root).unwrap();
        let mut cfg = Config::default();
        cfg.include
            .extend(crate::pattern::Pattern::parse("gone/deep/node_modules"));
        let commit = repo.commit("HEAD").unwrap();
        let cases = [
            ("node_modules", Fit::Whole),
            ("inner/target", Fit::Whole),
            ("partly/target", Fit::Partly),
            ("target", Fit::NotIgnored),
            ("web/target", Fit::Occupied),
            ("file/node_modules", Fit::Blocked),
            ("module/node_modules", Fit::Submodule),
            ("missing/node_modules", Fit::Unreachable),
            ("gone/deep/node_modules", Fit::Whole),
        ];
        let items: Vec<(PathBuf, bool)> = cases.iter().map(|(rel, _)| (rel.into(), true)).collect();
        let found = fits_at_commit(&repo, &cfg, &commit, &items).unwrap();
        for ((rel, fit), found) in cases.iter().zip(found) {
            assert_eq!(found, *fit, "{rel}");
        }
        let left = std::fs::read_dir(repo.state_dir()).unwrap().count();
        assert_eq!(left, 0, "临时目录没有删除");
    }
}
