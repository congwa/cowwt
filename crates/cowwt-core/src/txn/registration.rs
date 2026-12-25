//! 新工作区在 `.git/worktrees/` 下的登记。
//!
//! 路径和登记名都可能在创建期间被别人重新使用，不能当作归属的凭据。
//! 因此登记完成后立即在其中写入随机标记，写入与注销都只认标记。

use super::new_id;
use crate::fs::{canonical, remove_any, rename_new};
use crate::git::cmd::capture_text;
use crate::git::index::Index;
use crate::git::repo::pointed_git_dir;
use crate::git::Repo;
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MARKER: &str = "cowwt-owner";
/// git 用它记录工作区在哪里，`git worktree move` 会改写它。
const POINTER: &str = "gitdir";
const HEAD: &str = "HEAD";
const INDEX: &str = "index";
const INDEX_LOCK: &str = "index.lock";
/// 写好之后再改名为正式索引。
const NEW_INDEX: &str = "cowwt-index";
/// 创建过程自己会产生的内容，不说明有人在使用这个工作区。
const OURS: [&str; 5] = [MARKER, "ORIG_HEAD", "logs", "reftable", "fsmonitor--daemon"];
/// 已经确认可以删除的登记使用的后缀。
const DOOMED: &str = "doomed";
/// 用户执行 `git worktree lock` 留下的标记，不妨碍装入内容。
const LOCKED: &str = "locked";
/// 编辑器查询状态时会短暂占用索引。
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(5);

#[derive(Debug)]
pub struct Registration {
    /// `.git/worktrees/<名称>`
    dir: PathBuf,
    token: String,
    /// 登记时 [`POINTER`] 的内容，即工作区的位置。
    pointer: Vec<u8>,
    head: Vec<u8>,
    /// 登记时已有的文件，相对 `dir`。
    files: BTreeSet<PathBuf>,
}

/// 已移出、等待判定的登记：`<状态目录>/unregistered/<标记>/<名称>`。
pub(super) fn parking(repo: &Repo) -> PathBuf {
    repo.state_dir().join("unregistered")
}

pub fn gone() -> &'static str {
    pick(
        "它在创建期间被移走、删除或重新创建",
        "it was moved, removed or created again in the meantime",
    )
}

fn marked(dir: &Path, token: &str) -> bool {
    std::fs::read(dir.join(MARKER)).is_ok_and(|b| b == token.as_bytes())
}

fn list(dir: &Path, rel: &Path, out: &mut BTreeSet<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir.join(rel))? {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            list(dir, &rel, out)?;
        } else {
            out.insert(rel);
        }
    }
    Ok(())
}

/// 当前检出的分支或提交。使用 reftable 的仓库里，`HEAD` 文件没有实际内容。
fn head(repo: &Repo, dir: &Path) -> Result<Vec<u8>> {
    if !dir.join("reftable").exists() {
        return Ok(std::fs::read(dir.join(HEAD))?);
    }
    let ask = |args: &[&str]| capture_text(repo.git.at(dir).env("GIT_DIR", dir).args(args));
    let text = match ask(&["symbolic-ref", "-q", HEAD]) {
        Ok(name) => format!("ref: {name}"),
        Err(_) => ask(&["rev-parse", HEAD])?,
    };
    Ok(text.into_bytes())
}

/// 不存在，或者没有任何条目：有些编辑器查询状态时会写下空的索引。
fn is_blank(index: &Path, repo: &Repo) -> Result<bool> {
    match std::fs::read(index) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
        Ok(data) => Ok(Index::parse(data, repo.hash).is_ok_and(|i| i.entries.is_empty())),
    }
}

impl Registration {
    /// 标记刚创建好的工作区 `root`。调用方在登记与标记之间须持有登记锁。
    pub fn claim(repo: &Repo, root: &Path) -> Result<Self> {
        let dir = pointed_git_dir(root, root).context("no .git file in the new worktree")?;
        let dir = canonical(&dir);
        ensure!(
            dir.parent() == Some(&*canonical(&repo.common_dir.join("worktrees"))),
            "unexpected git directory {}",
            dir.display()
        );
        let pointer = std::fs::read(dir.join(POINTER))?;
        let head = head(repo, &dir)?;
        let mut files = BTreeSet::new();
        list(&dir, Path::new(""), &mut files)?;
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
            head,
            files,
        })
    }

    pub(super) fn identity(&self) -> (PathBuf, String) {
        (self.dir.clone(), self.token.clone())
    }

    /// 该工作区私有的 git 目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 创建时检出的分支；游离状态时是提交。
    pub fn checked_out(&self) -> (Option<String>, Option<String>) {
        let text = String::from_utf8_lossy(&self.head);
        match text.trim().strip_prefix("ref: ") {
            Some(name) => (Some(name.to_owned()), None),
            None => (None, Some(text.trim().to_owned())),
        }
    }

    /// `moved` 是不是本次创建的工作区。它原来位于 `root`，此刻可能已经移到别处。
    pub fn owns(&self, moved: &Path, root: &Path) -> bool {
        pointed_git_dir(moved, root).is_some_and(|dir| canonical(&dir) == self.dir)
            && marked(&self.dir, &self.token)
    }

    /// 登记仍是本次的，并且工作区没有被移到别处。
    pub fn is_ours(&self) -> bool {
        marked(&self.dir, &self.token)
            && std::fs::read(self.dir.join(POINTER)).is_ok_and(|p| p == self.pointer)
    }

    pub fn ensure_ours(&self) -> Result<()> {
        ensure!(self.is_ours(), gone());
        Ok(())
    }

    /// `dir` 里能说明有人用过这个工作区的内容。
    fn changes(&self, repo: &Repo, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut now = BTreeSet::new();
        list(dir, Path::new(""), &mut now)?;
        let ours = |rel: &Path| {
            let first = rel.iter().next().unwrap_or_default().to_string_lossy();
            OURS.iter().any(|n| first == *n) || first.starts_with("fsmonitor--daemon")
        };
        let mut out: Vec<PathBuf> = now
            .difference(&self.files)
            .filter(|rel| !ours(rel))
            .cloned()
            .collect();
        if is_blank(&dir.join(INDEX), repo)? {
            out.retain(|rel| rel != Path::new(INDEX));
        }
        Ok(out)
    }

    /// 创建之后有人在其中暂存、提交或切换分支时，返回相应的文件。
    pub fn used(&self, repo: &Repo) -> Result<Vec<PathBuf>> {
        let mut out = self.changes(repo, &self.dir)?;
        if head(repo, &self.dir)? != self.head {
            out.push(HEAD.into());
        }
        Ok(out)
    }

    /// 占用索引并确认工作区从创建到现在没有被别人用过，之后才可以装入内容。
    pub fn begin(&self, repo: &Repo) -> Result<IndexLock<'_>> {
        self.ensure_ours()?;
        let path = self.dir.join(INDEX_LOCK);
        let started = Instant::now();
        let mut file = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => break file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists && started.elapsed() < LOCK_WAIT => {
                    crate::interrupt::check()?;
                    std::thread::sleep(LOCK_POLL);
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        pick(
                            "无法锁定新工作区的索引",
                            "cannot lock the index of the new worktree",
                        )
                    })
                }
            }
        };
        let lock = IndexLock { of: self };
        file.write_all(self.token.as_bytes())?;
        self.ensure_ours()?;
        let used: Vec<_> = self
            .used(repo)?
            .into_iter()
            .filter(|rel| rel != Path::new(INDEX_LOCK) && rel != Path::new(LOCKED))
            .collect();
        if !used.is_empty() {
            bail!(pick(
                "创建期间有人在其中暂存、提交或切换了分支",
                "someone staged, committed or switched branches in it in the meantime"
            ));
        }
        Ok(lock)
    }

    /// 移出本次的登记，等待判定。它已被注销、名称已归别人使用，或工作区已被移到别处时
    /// 返回 `None`。
    pub fn park(&self, repo: &Repo) -> Result<Option<Parked<'_>>> {
        if !self.is_ours() {
            return Ok(None);
        }
        let holder = parking(repo).join(&self.token);
        std::fs::create_dir_all(&holder)?;
        let at = holder.join(self.dir.file_name().context("registration name")?);
        // 先移出再确认：核对标记与移动之间，它也可能刚好被换掉。
        rename_new(&self.dir, &at)?;
        let parked = Parked {
            of: self,
            holder,
            at,
        };
        if !marked(&parked.at, &self.token) {
            parked.put_back(repo)?;
            return Ok(None);
        }
        Ok(Some(parked))
    }

    /// 创建已经成功，不再需要标记。
    pub fn release(self) {
        if marked(&self.dir, &self.token) {
            let _ = std::fs::remove_file(self.dir.join(MARKER));
        }
    }
}

/// 移出的登记。没有得出结论就被终止时，由 [`settle_abandoned`] 放回。
pub struct Parked<'a> {
    of: &'a Registration,
    holder: PathBuf,
    at: PathBuf,
}

impl Parked<'_> {
    pub fn changes(&self, repo: &Repo) -> Result<Vec<PathBuf>> {
        let mut out = self.of.changes(repo, &self.at)?;
        // reftable 的 HEAD 要经由 git 读取，移出之后读不了，移出之前已经比较过。
        if !self.at.join("reftable").exists() && std::fs::read(self.at.join(HEAD))? != self.of.head
        {
            out.push(HEAD.into());
        }
        Ok(out)
    }

    /// 别人用过它，恢复原状。
    pub fn put_back(self, repo: &Repo) -> Result<()> {
        restore(repo, &self.holder)
    }

    /// 调用方已经确认没有人用过这个工作区。
    pub fn delete(self) -> Result<()> {
        let doomed = self.holder.with_extension(DOOMED);
        rename_new(&self.holder, &doomed)?;
        Ok(remove_any(&doomed)?)
    }
}

/// 放回 `holder` 里的全部登记。原处已被占用时留在这里并返回错误。
fn restore(repo: &Repo, holder: &Path) -> Result<()> {
    // 最后一个登记被移走后，git 会删除空的上级目录。
    let home = repo.common_dir.join("worktrees");
    std::fs::create_dir_all(&home)?;
    for entry in std::fs::read_dir(holder)? {
        let entry = entry?;
        rename_new(&entry.path(), &home.join(entry.file_name()))?;
    }
    Ok(std::fs::remove_dir(holder)?)
}

/// 收尾注销到一半就被终止的登记：已经确认的删除，其余放回。返回需要告诉用户的事项。
pub fn settle_abandoned(repo: &Repo) -> Vec<String> {
    let mut notes = Vec::new();
    for entry in std::fs::read_dir(parking(repo))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let done = if path.extension().is_some_and(|e| e == DOOMED) {
            remove_any(&path).map_err(Into::into)
        } else {
            restore(repo, &path)
        };
        if let Err(e) = done {
            notes.push(tr!(
                "未能放回工作区的登记，它仍保留在 {}: {e:#}",
                "could not put back the registration of a worktree, it is still in {}: {e:#}",
                path.display()
            ));
        }
    }
    notes
}

/// 占用着的索引。持有期间其他 git 命令无法改写它，与原生 git 检出时相同。
pub struct IndexLock<'a> {
    of: &'a Registration,
}

impl IndexLock<'_> {
    /// 写入 `data` 作为正式索引。权限与修改时间取自 `like`：git 靠修改时间判断哪些文件
    /// 可能在写入索引的同一时刻又被改动，必须早于内容装入工作区的时刻。
    pub fn commit(self, data: &[u8], like: &Path) -> Result<()> {
        let dir = &self.of.dir;
        let fresh = dir.join(NEW_INDEX);
        let like = like.metadata()?;
        let still_ours = || {
            ensure!(marked(dir, &self.of.token), gone());
            Ok(())
        };
        still_ours()?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&fresh)?;
        let written = (|| {
            file.write_all(data)?;
            file.set_modified(like.modified()?)?;
            file.set_permissions(like.permissions())?;
            drop(file);
            // 此后名称若归了别人使用，刚写下的文件已随旧目录一起消失，改名必定失败。
            still_ours()?;
            Ok(std::fs::rename(&fresh, dir.join(INDEX))?)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&fresh);
        }
        written
    }
}

impl Drop for IndexLock<'_> {
    fn drop(&mut self) {
        unlock(&self.of.dir, &self.of.token);
    }
}

/// 创建它的进程已被强制终止：放开索引，去掉标记。
pub(super) fn abandon(dir: &Path, token: &str) {
    unlock(dir, token);
    if marked(dir, token) {
        let _ = std::fs::remove_file(dir.join(MARKER));
    }
}

/// 放开由 `token` 占用的索引。
fn unlock(dir: &Path, token: &str) {
    let lock = dir.join(INDEX_LOCK);
    if std::fs::read(&lock).is_ok_and(|b| b == token.as_bytes()) {
        let _ = std::fs::remove_file(lock);
    }
    if marked(dir, token) {
        let _ = std::fs::remove_file(dir.join(NEW_INDEX));
    }
}
