//! 新工作区在 `.git/worktrees/` 下的登记。
//!
//! 路径和登记名都可能在创建期间被别人重新使用，不能当作归属的凭据。
//! 因此登记完成后立即在其中写入随机标记，注销时只认标记。

use super::new_id;
use crate::fs::{canonical, remove_any, rename_new};
use crate::git::repo::pointed_git_dir;
use crate::git::Repo;
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};

const MARKER: &str = "cowwt-owner";
/// git 用它记录工作区在哪里，`git worktree move` 会改写它。
const POINTER: &str = "gitdir";

#[derive(Debug)]
pub struct Registration {
    /// `.git/worktrees/<名称>`
    dir: PathBuf,
    token: String,
    /// 登记时 [`POINTER`] 的内容，即工作区的位置。
    pointer: Vec<u8>,
}

/// 已移出、等待删除的登记：`<状态目录>/unregistered/<标记>/<名称>`。
fn parking(repo: &Repo) -> PathBuf {
    repo.state_dir().join("unregistered")
}

fn marked(dir: &Path, token: &str) -> bool {
    std::fs::read(dir.join(MARKER)).is_ok_and(|b| b == token.as_bytes())
}

impl Registration {
    /// 标记刚创建好的工作区 `root`。调用方在登记与标记之间须持有登记锁。
    pub fn claim(repo: &Repo, root: &Path) -> Result<Self> {
        use std::io::Write;
        let dir = pointed_git_dir(root, root).context("no .git file in the new worktree")?;
        let dir = canonical(&dir);
        ensure!(
            dir.parent() == Some(&*canonical(&repo.common_dir.join("worktrees"))),
            "unexpected git directory {}",
            dir.display()
        );
        let pointer = std::fs::read(dir.join(POINTER))?;
        let token = new_id();
        // 已有标记说明它属于别人。
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(MARKER))?
            .write_all(token.as_bytes())?;
        Ok(Self {
            dir,
            token,
            pointer,
        })
    }

    /// `moved` 是不是本次创建的工作区。它原来位于 `root`，此刻可能已经移到别处。
    pub fn owns(&self, moved: &Path, root: &Path) -> bool {
        pointed_git_dir(moved, root).is_some_and(|dir| canonical(&dir) == self.dir)
            && marked(&self.dir, &self.token)
    }

    /// 注销本次的登记。它已被注销、名称已归别人使用，或工作区已被移到别处时什么都不做。
    pub fn remove(&self, repo: &Repo) -> Result<()> {
        let still = std::fs::read(self.dir.join(POINTER)).is_ok_and(|p| p == self.pointer);
        if !still || !marked(&self.dir, &self.token) {
            return Ok(());
        }
        let parked = parking(repo).join(&self.token);
        std::fs::create_dir_all(&parked)?;
        let name = self.dir.file_name().context("registration name")?;
        // 先移出再确认：核对标记与移动之间，它也可能刚好被换掉。
        rename_new(&self.dir, &parked.join(name))?;
        settle(repo, &parked)
    }

    /// 创建已经成功，不再需要标记。
    pub fn release(self) {
        if marked(&self.dir, &self.token) {
            let _ = std::fs::remove_file(self.dir.join(MARKER));
        }
    }
}

/// 处理一份移出的登记：标记相符的删除，其余放回原处。
fn settle(repo: &Repo, parked: &Path) -> Result<()> {
    let token = parked.file_name().unwrap_or_default().to_string_lossy();
    for entry in std::fs::read_dir(parked)? {
        let entry = entry?;
        if marked(&entry.path(), &token) {
            remove_any(&entry.path())?;
        } else {
            // 最后一个登记被移走后，git 会删除空的上级目录。
            let home = repo.common_dir.join("worktrees");
            std::fs::create_dir_all(&home)?;
            rename_new(&entry.path(), &home.join(entry.file_name()))?;
        }
    }
    // 只删除空目录：放不回去的登记要留着。
    Ok(std::fs::remove_dir(parked)?)
}

/// 收尾注销到一半就被终止的登记。
pub fn settle_abandoned(repo: &Repo) {
    for entry in std::fs::read_dir(parking(repo))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Err(e) = settle(repo, &entry.path()) {
            crate::ui::detail(&format!("{}: {e:#}", entry.path().display()));
        }
    }
}
