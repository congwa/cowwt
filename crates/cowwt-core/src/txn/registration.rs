//! 新工作区在 `.git/worktrees/` 下的登记。
//!
//! 路径和登记名都可能在创建期间被别人重新使用，不能当作归属的凭据。
//! 因此登记完成后立即在其中写入随机标记，写入与注销都只认标记。

use super::new_id;
use crate::fs::{canonical, remove_any, rename_new, FileId};
use crate::git::cmd::{capture_text, pipe};
use crate::git::index::Index;
use crate::git::repo::pointed_git_dir;
use crate::git::Repo;
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{BTreeMap, BTreeSet};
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
/// 直接在目标里检出时，git 先把索引写在这里。
const DRAFT_INDEX: &str = "cowwt-draft";
/// cowwt 自己写的文件，以及 git 随时可能在后台整理的内容，不说明有人在使用这个工作区。
const OURS: [&str; 6] = [
    MARKER,
    NEW_INDEX,
    DRAFT_INDEX,
    "cowwt-draft.lock",
    LOCK_DRAFT,
    "reftable",
];
/// 先在这里写好标记，再改名为 `index.lock`：锁一出现，里面就是完整的标记，
/// 中途被终止也不会留下认不出归属的锁。
const LOCK_DRAFT: &str = "cowwt-lock";
/// 移除标记，后面是随机后缀。每个移除命令各建各的，只要存在任何一个，就算正在移除。
///
/// 标记与登记同生共死：登记被注销或重新建立之后自然不在了，所以不必另外记身份，也不需要
/// 清扫。移除方被强制终止时它会留下来：那个工作区可能已经删到一半，不再作为来源，直到
/// 再次移除它。
const REMOVING: &str = "cowwt-removing.";
/// 有些 git 版本会在后台启动它，文件名带有后缀。
const FSMONITOR: &str = "fsmonitor--daemon";
const HEAD_LOG: &str = "logs/HEAD";
/// 登记时 git 可能写下的文件。出现别的文件，说明认定归属之前就有人用过它。
const EXPECTED: [&str; 8] = [
    HEAD,
    "commondir",
    POINTER,
    HEAD_LOG,
    LOCKED,
    CONFIG,
    "info/sparse-checkout",
    // 使用 reftable 的仓库里只是一个占位文件。
    "refs/heads",
];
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
    /// 工作区所在的位置。
    root: PathBuf,
    token: String,
    /// 登记时 [`POINTER`] 的内容，即工作区的位置。
    pointer: Vec<u8>,
    head: Vec<u8>,
    /// 检出的提交。
    commit: String,
    /// 登记时 git 写下的文件及其内容，路径相对 `dir`。
    files: BTreeMap<PathBuf, Vec<u8>>,
    /// 认定归属之前就已经出现、说明有人用过它的文件。
    early: Vec<PathBuf>,
}

/// 登记目录 `dir` 里有移除标记。
pub(crate) fn is_marked(dir: &Path) -> bool {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names = entries.map(|e| e.file_name());
    names.any(|name| name.to_string_lossy().starts_with(REMOVING))
}

/// 本次命令建立的移除标记。
#[derive(Debug)]
pub struct Removing(PathBuf);

impl Removing {
    /// 从这里起，登记在 `dir` 的工作区随时会被删除，之后开始的命令不再把它选作来源。
    pub fn mark(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join(format!("{REMOVING}{}", new_id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self(path))
    }

    /// 删除自己建立的这一个。登记已经消失时它也随之消失了。
    pub fn withdraw(self) {
        let _ = std::fs::remove_file(self.0);
    }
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

/// 登记 `dir` 记录的位置（[`POINTER`] 的内容）是否就是 `root` 这个目录。
fn points_to(dir: &Path, pointer: &[u8], root: &Path) -> bool {
    let Ok(text) = std::str::from_utf8(pointer) else {
        // 路径不是合法的 UTF-8 时按字节比较，git 写下的是规范化之后的绝对路径。
        let want = [root.join(".git").as_os_str().as_encoded_bytes(), b"\n"].concat();
        return pointer == want;
    };
    let at = dir.join(text.trim_end_matches(['\n', '\r']));
    let same = |at: &Path| match (FileId::read(&canonical(at)), FileId::read(root)) {
        (Ok(there), Ok(here)) => there.same_object(&here),
        _ => false,
    };
    at.file_name() == Some(".git".as_ref()) && at.parent().is_some_and(same)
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

/// 直接从文件读出 `HEAD` 所指的提交，省去子进程。使用 reftable 的仓库里返回 `None`。
fn loose_commit(repo: &Repo, dir: &Path) -> Option<String> {
    let is_id = |s: &String| s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let read = |path: PathBuf| Some(std::fs::read_to_string(path).ok()?.trim_end().to_owned());
    // 没有单独的文件时，分支在合并存放的文件里，每行是“提交 名称”。
    let packed = |name: &str| {
        let all = std::fs::read(repo.common_dir.join("packed-refs")).ok()?;
        let mut lines = all.split(|&b| b == b'\n');
        let id = lines.find_map(|l| l.strip_suffix(name.as_bytes())?.strip_suffix(b" "))?;
        Some(String::from_utf8_lossy(id).into_owned())
    };
    let head = read(dir.join(HEAD))?;
    match head.strip_prefix("ref: ") {
        Some(name) if name.starts_with("refs/heads/") => {
            read(repo.common_dir.join(name)).or_else(|| packed(name))
        }
        Some(_) => None,
        None => Some(head),
    }
    .filter(is_id)
}

fn commit(repo: &Repo, dir: &Path) -> Result<String> {
    if let Some(id) = loose_commit(repo, dir) {
        return Ok(id);
    }
    capture_text(repo.git.at(dir).env("GIT_DIR", dir).args([
        "rev-parse",
        "--verify",
        "HEAD^{commit}",
    ]))
}

/// git 创建工作区时从执行命令的工作区复制的文件。
const COPIED: [&str; 2] = [CONFIG, "info/sparse-checkout"];
const CONFIG: &str = "config.worktree";

/// `copy` 是否仍是 git 从 `from` 复制来的样子，不是的话说明已经有人改过。
fn is_pristine(repo: &Repo, rel: &Path, from: &Path, copy: &[u8]) -> Result<bool> {
    let source = match std::fs::read(from.join(rel)) {
        Ok(source) => source,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if source == copy || rel != Path::new(CONFIG) {
        return Ok(source == copy);
    }
    // git 复制配置时会去掉只适用于原工作区的两项。
    let items = |data: &[u8]| -> Result<Vec<Vec<u8>>> {
        let mut cmd = repo.git_cmd();
        cmd.args(["config", "-z", "--file", "-", "--list"]);
        let out = pipe(&mut cmd, data.to_vec(), &[0])?;
        Ok(out
            .split(|&b| b == 0)
            .filter(|i| !i.starts_with(b"core.bare\n") && !i.starts_with(b"core.worktree\n"))
            .map(<[u8]>::to_vec)
            .collect())
    };
    Ok(items(&source)? == items(copy)?)
}

fn is_ours_to_write(rel: &Path) -> bool {
    let first = rel.iter().next().unwrap_or_default().to_string_lossy();
    OURS.iter().any(|n| first == *n) || first.starts_with(FSMONITOR) || first.starts_with(REMOVING)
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
        // 只有登记也指回这里，它才是刚为 `root` 建立的那一份：`.git` 可能已被改成指向
        // 另一棵工作区的登记，认错了就会替别人注销。
        let pointer = std::fs::read(dir.join(POINTER))?;
        ensure!(
            points_to(&dir, &pointer, root),
            tr!(
                "其中的 .git 指向另一个工作区的登记 {}",
                "its .git points to the registration of another worktree, {}",
                dir.display()
            )
        );
        let head = head(repo, &dir)?;
        let commit = commit(repo, &dir)?;
        let mut found = BTreeSet::new();
        list(&dir, Path::new(""), &mut found)?;
        let (mut files, mut early) = (BTreeMap::new(), Vec::new());
        let mut origin = None;
        for rel in found.into_iter().filter(|rel| !is_ours_to_write(rel)) {
            // 编辑器查询状态时会短暂占用索引，装入之前会等它放开。
            if rel == Path::new(INDEX_LOCK) {
                continue;
            }
            if !EXPECTED.iter().any(|n| rel == Path::new(n)) {
                early.push(rel);
                continue;
            }
            let content = std::fs::read(dir.join(&rel))?;
            // 创建工作区只记一条，更多的说明已经有人提交或移动过 HEAD。
            if rel == Path::new(HEAD_LOG) && content.iter().filter(|&&b| b == b'\n').count() > 1 {
                early.push(rel.clone());
            }
            if COPIED.iter().any(|n| rel == Path::new(n)) {
                let from = match &origin {
                    Some(from) => from,
                    None => {
                        let mut ask = repo.git.as_user();
                        let dir = capture_text(ask.args(["rev-parse", "--absolute-git-dir"]))?;
                        origin.insert(PathBuf::from(dir))
                    }
                };
                if !is_pristine(repo, &rel, from, &content)? {
                    early.push(rel.clone());
                }
            }
            files.insert(rel, content);
        }
        let token = new_id();
        // 已有标记说明它属于别人。
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(MARKER))?
            .write_all(token.as_bytes())?;
        Ok(Self {
            dir,
            root: root.to_path_buf(),
            token,
            pointer,
            head,
            commit,
            files,
            early,
        })
    }

    pub(super) fn identity(&self) -> (PathBuf, String) {
        (self.dir.clone(), self.token.clone())
    }

    /// 该工作区私有的 git 目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 创建时检出的提交。
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// 创建时检出的分支；游离状态时为 `None`。
    pub fn branch(&self) -> Option<String> {
        let text = String::from_utf8_lossy(&self.head);
        Some(text.trim().strip_prefix("ref: ")?.to_owned())
    }

    /// 直接在目标里检出时使用的临时索引。
    pub fn draft_index(&self) -> PathBuf {
        self.dir.join(DRAFT_INDEX)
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

    /// 原来的位置上仍是本次创建的工作区：它的 `.git` 指向这份登记。目录本身没变时，
    /// 里面的 `.git` 也可能已经换成另一个仓库。
    pub fn is_linked(&self) -> bool {
        self.is_ours() && self.owns(&self.root, &self.root)
    }

    /// 检出的仍是创建时的分支与提交。
    pub fn same_head(&self, repo: &Repo) -> Result<bool> {
        // 分支被移到别的提交上时，`HEAD` 文件本身不变。
        Ok(head(repo, &self.dir)? == self.head && commit(repo, &self.dir)? == self.commit)
    }

    pub fn ensure_ours(&self) -> Result<()> {
        ensure!(self.is_ours(), gone());
        Ok(())
    }

    /// `dir` 里能说明有人用过这个工作区的内容。
    fn changes(&self, repo: &Repo, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut now = BTreeSet::new();
        list(dir, Path::new(""), &mut now)?;
        let mut out: BTreeSet<PathBuf> = self.early.iter().cloned().collect();
        for rel in now {
            // 位置与检出的分支另行比较。
            if is_ours_to_write(&rel) || rel == Path::new(POINTER) || rel == Path::new(HEAD) {
                continue;
            }
            let same = match self.files.get(&rel) {
                Some(before) => std::fs::read(dir.join(&rel))? == *before,
                None => false,
            };
            if !same {
                out.insert(rel);
            }
        }
        if is_blank(&dir.join(INDEX), repo)? {
            out.remove(Path::new(INDEX));
        }
        Ok(out.into_iter().collect())
    }

    /// 创建之后有人在其中暂存、提交或切换分支时，返回相应的文件。
    pub fn used(&self, repo: &Repo) -> Result<Vec<PathBuf>> {
        let mut out = self.changes(repo, &self.dir)?;
        if !self.same_head(repo)? {
            out.push(HEAD.into());
        }
        Ok(out)
    }

    /// 占用索引并确认工作区从创建到现在没有被别人用过，之后才可以装入内容。
    pub fn begin(&self, repo: &Repo) -> Result<IndexLock<'_>> {
        self.ensure_ours()?;
        let path = self.dir.join(INDEX_LOCK);
        let draft = self.dir.join(LOCK_DRAFT);
        let started = Instant::now();
        let locked = (|| -> Result<()> {
            std::fs::write(&draft, self.token.as_bytes())?;
            crate::checkpoint::reach("add.locking");
            loop {
                match rename_new(&draft, &path) {
                    Ok(()) => return Ok(()),
                    Err(e)
                        if e.kind() == ErrorKind::AlreadyExists
                            && started.elapsed() < LOCK_WAIT =>
                    {
                        crate::interrupt::check()?;
                        std::thread::sleep(LOCK_POLL);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        })();
        if let Err(e) = locked {
            let _ = std::fs::remove_file(&draft);
            return Err(e).with_context(|| {
                pick(
                    "无法锁定新工作区的索引",
                    "cannot lock the index of the new worktree",
                )
            });
        }
        let lock = IndexLock { of: self };
        ensure!(self.is_linked(), gone());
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
    pub fn release(&self) {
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
    let home = parking(repo);
    let entries = std::fs::read_dir(&home);
    if let Err(e) = &entries {
        if e.kind() != ErrorKind::NotFound {
            notes.push(tr!(
                "无法读取 {}，其中可能有还没放回的登记: {e}",
                "cannot read {}, which may hold registrations that were not put back: {e}",
                home.display()
            ));
        }
    }
    for entry in entries.into_iter().flatten().flatten() {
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
    pub fn commit(&self, data: &[u8], like: &Path) -> Result<()> {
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

/// 被终止的操作创建的工作区此刻在哪里。它可能已被移走，原来的路径上换成了别人的，
/// 只有登记与工作区互相指向对方时才返回。
pub(super) fn whereabouts(dir: &Path, token: &str) -> Option<PathBuf> {
    if !marked(dir, token) {
        return None;
    }
    let pointer = std::fs::read_to_string(dir.join(POINTER)).ok()?;
    let root = canonical(dir.join(pointer.trim()).parent()?);
    let back = canonical(&pointed_git_dir(&root, &root)?);
    (back == canonical(dir)).then_some(root)
}

/// 创建它的进程已被强制终止：放开索引，去掉标记。
pub(super) fn abandon(dir: &Path, token: &str) {
    unlock(dir, token);
    if marked(dir, token) {
        let _ = std::fs::remove_file(dir.join(MARKER));
    }
}

/// 补齐工作区的办法。有人在其中暂存过内容时，不能建议会改写索引的命令。
pub fn advice(repo: &Repo, git_dir: &Path) -> &'static str {
    if is_blank(&git_dir.join(INDEX), repo).unwrap_or(false) {
        pick(
            "可在其中依次运行 git reset 和 git checkout-index -a -q 补上缺少的文件，不会覆盖已有的；也可用 git worktree remove 删除它",
            "run git reset and then git checkout-index -a -q in it to add the missing files without overwriting existing ones, or remove it with git worktree remove",
        )
    } else {
        pick(
            "其中可能有你暂存或提交的内容，请先用 git status 查看，再决定保留还是用 git worktree remove 删除",
            "it may have content you staged or committed; check it with git status before you decide to keep it or remove it with git worktree remove",
        )
    }
}

/// 放开由 `token` 占用的索引。
fn unlock(dir: &Path, token: &str) {
    let lock = dir.join(INDEX_LOCK);
    if std::fs::read(&lock).is_ok_and(|b| b == token.as_bytes()) {
        let _ = std::fs::remove_file(lock);
    }
    if marked(dir, token) {
        for name in [NEW_INDEX, DRAFT_INDEX, "cowwt-draft.lock", LOCK_DRAFT] {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
}
