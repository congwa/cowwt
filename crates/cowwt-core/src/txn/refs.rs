//! 分支的条件更新：只撤销本次自己写入的值，绝不覆盖其他进程的更新。

use crate::git::cmd::{pipe, succeeds};
use crate::git::Repo;
use anyhow::Result;

/// 创建工作区之前的分支状态。
#[derive(Debug)]
pub struct Before {
    /// 完整引用名。
    name: String,
    old: Option<String>,
    /// 本来就有 `branch.<名称>` 配置。
    configured: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Undone {
    /// 已撤销，或本来就没有改动过。
    Yes,
    /// 分支已被其他进程更新或使用，保持现状。
    Kept,
}

fn short(name: &str) -> &str {
    name.trim_start_matches("refs/heads/")
}

/// 只在配置文件里查找节名，不启动 git。找不到时按没有处理。
fn configured(repo: &Repo, name: &str) -> bool {
    let quoted = short(name).replace('\\', "\\\\").replace('"', "\\\"");
    std::fs::read_to_string(repo.common_dir.join("config"))
        .is_ok_and(|text| text.contains(&format!("[branch \"{quoted}\"]")))
}

impl Before {
    pub fn read(repo: &Repo, branch: &str) -> Self {
        let name = format!("refs/heads/{branch}");
        Self {
            old: repo.commit(&name),
            configured: configured(repo, &name),
            name,
        }
    }

    /// 撤销本次对分支的改动。`current` 是新工作区检出的分支与提交，
    /// `reset` 表示用户要求把已有分支重置到该提交。
    pub fn undo(&self, repo: &Repo, branch: &str, commit: &str, reset: bool) -> Result<Undone> {
        // 新工作区用的不是这个分支，说明它与本次操作无关。
        if self.name != branch {
            return Ok(Undone::Yes);
        }
        let command = match &self.old {
            // 用户指定的已有分支，本次没有修改。
            Some(_) if !reset => return Ok(Undone::Yes),
            Some(old) if old == commit => return Ok(Undone::Yes),
            Some(old) => format!("update {} {old} {commit}\n", self.name),
            None => format!("delete {} {commit}\n", self.name),
        };
        let used = repo
            .worktrees()?
            .iter()
            .any(|w| w.branch.as_deref() == Some(&self.name));
        if used {
            return Ok(Undone::Kept);
        }
        // 当前值与本次写入的不同时，整个事务由 git 拒绝。
        let input = format!("start\n{command}commit\n");
        let mut cmd = repo.git_cmd();
        if pipe(
            cmd.args(["update-ref", "--stdin"]),
            input.into_bytes(),
            &[0],
        )
        .is_err()
        {
            return Ok(Undone::Kept);
        }
        if self.old.is_none() && !self.configured && configured(repo, &self.name) {
            let section = format!("branch.{}", short(&self.name));
            succeeds(
                repo.git_cmd()
                    .args(["config", "--remove-section", &section]),
            );
        }
        Ok(Undone::Yes)
    }

    pub fn branch(&self) -> &str {
        short(&self.name)
    }
}
