//! 会改变用户可见状态的操作都经过这里：私有暂存、不覆盖安装、移出后再判定。
//!
//! 每个事务有一个持锁的日志文件。进程被强制终止时锁自动释放，
//! 之后的命令据此认出遗留的事务并收尾，见 [`recover_abandoned`]。
#![allow(clippy::disallowed_methods)]

mod active;
mod install;
mod journal;
pub mod recovered;
pub mod registration;

pub use active::{enter, Active};
pub use install::{install_at, make_parents, merge, place, Merged};
pub use journal::Header;

use crate::fs::{remove_any, rename_new, unique_sibling, FileId};
use crate::git::Repo;
use anyhow::{ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use journal::{Event, Journal};
use std::io;
use std::path::{Path, PathBuf};

/// 暂存区里存放被移出的用户目录的位置。
const QUARANTINE: &str = "quarantine";
/// 去重使用的暂存区，相对状态目录。
const COMPACT_STAGES: &str = "txn";

#[derive(Debug, PartialEq, Eq)]
pub enum Installed {
    Yes,
    /// 位置上已经有别人的内容，没有动它。
    Occupied,
}

pub struct Txn {
    id: String,
    stage: PathBuf,
    journal: Journal,
    /// 有一批交换还没有结论，暂存区里可能是唯一一份旧内容。
    pending: bool,
    /// 最后释放：暂存区和日志处理完之前，不能让别人清理状态目录。
    _active: Active,
}

fn new_id() -> String {
    // `.cowwt-<进程>-<时间>-<序号>-` 去掉首尾的固定部分。
    let name = unique_sibling(Path::new("x"));
    let name = name.to_string_lossy();
    name.trim_start_matches(".cowwt-")
        .trim_end_matches("-x")
        .to_owned()
}

/// 路径上有没有东西。只有系统明确回答“不存在”才算没有：没有权限或读取出错时，
/// 那里可能正是唯一的一份内容。
pub(crate) fn exists(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// 检出源码用的目录。与目标处在同一级，过滤器和属性文件里的相对路径才会指向同样的位置。
fn tree_beside(stage: &Path) -> PathBuf {
    let mut name = stage.file_name().unwrap_or_default().to_owned();
    name.push("-tree");
    stage.with_file_name(name)
}

/// 暂存区里还留着内容的那个目录，用于提示。
fn leftover(stage: &Path) -> PathBuf {
    let tree = tree_beside(stage);
    if !stage.exists() && tree.exists() {
        tree
    } else {
        stage.to_path_buf()
    }
}

/// 删除暂存区。调用方必须已经确认其中没有悬而未决的内容。
fn remove_stage(stage: &Path) -> io::Result<()> {
    remove_any(&tree_beside(stage)).and(remove_any(stage))
}

fn device(path: &Path) -> Option<u64> {
    FileId::read(path).ok().map(|id| id.dev)
}

impl Txn {
    /// 为写入目录 `target` 开始一个事务，暂存区在它旁边，保证同卷且改名是原子的。
    pub fn beside(repo: &Repo, target: &Path) -> Result<Self> {
        let id = new_id();
        let parent = target.parent().unwrap_or(target);
        let stage = parent.join(format!(".cowwt-{id}"));
        Self::begin(repo, id, stage, target)
    }

    /// 为改写已有工作区 `root` 中的文件开始一个事务。暂存区优先放在 `.git` 里，
    /// 不在用户目录中产生文件监听事件；不同卷时退到工作区旁边。
    pub fn inside(repo: &Repo, root: &Path) -> Result<Self> {
        let state = repo.state_dir();
        std::fs::create_dir_all(&state)?;
        if device(&state) != device(root) {
            return Self::beside(repo, root);
        }
        let id = new_id();
        let stage = state.join(COMPACT_STAGES).join(&id);
        Self::begin(repo, id, stage, root)
    }

    fn begin(repo: &Repo, id: String, stage: PathBuf, target: &Path) -> Result<Self> {
        let active = enter(repo)?;
        // 先有日志再有目录，任何时刻被终止都不会留下无主的暂存区。
        let journal = Journal::create(
            &repo.state_dir(),
            &id,
            &Header {
                stage: stage.clone(),
                target: target.to_path_buf(),
            },
        )?;
        std::fs::create_dir_all(stage.parent().unwrap_or(&stage))?;
        std::fs::create_dir(&stage)?;
        Ok(Self {
            id,
            stage,
            journal,
            pending: false,
            _active: active,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn stage(&self) -> &Path {
        &self.stage
    }

    /// 记下新工作区的登记：被强制终止时，据此放开占用着的索引。
    pub fn claims(&mut self, mine: &registration::Registration) -> Result<()> {
        let (dir, token) = mine.identity();
        self.journal.append(&Event::Claimed { dir, token })
    }

    /// 建立检出源码用的空目录。
    pub fn tree(&self) -> Result<PathBuf> {
        let tree = tree_beside(&self.stage);
        std::fs::create_dir(&tree)?;
        Ok(tree)
    }

    /// 把检出目录收到暂存区里，换成第 `to` 份；第一次用到时是空的。
    pub fn swap_tree(&self, from: usize, to: usize) -> Result<()> {
        let tree = tree_beside(&self.stage);
        let aside = |nth: usize| self.stage.join(format!("tree-{nth}"));
        rename_new(&tree, &aside(from))?;
        if exists(&aside(to))? {
            rename_new(&aside(to), &tree)?;
        } else {
            std::fs::create_dir(&tree)?;
        }
        Ok(())
    }

    /// 目标已经完整，此后被终止也不需要提醒用户检查。
    pub fn mark_usable(&self) -> Result<()> {
        self.journal.append(&Event::Usable)
    }

    /// 即将交换一批文件；返回之后才可以动手。
    #[cfg(target_os = "macos")]
    pub fn swapping(&mut self, batch: &[crate::share::Swap]) -> Result<()> {
        self.journal.swapping(&self.stage, batch)?;
        self.pending = true;
        Ok(())
    }

    /// 上一批交换已全部有结论。
    #[cfg(target_os = "macos")]
    pub fn settled(&mut self) -> Result<()> {
        self.journal.settled(&self.stage)?;
        self.pending = false;
        Ok(())
    }

    /// 把暂存区里的 `staged` 改名为 `to`。已被占用时不覆盖。
    pub fn restore(&mut self, staged: &Path, to: &Path) -> Result<Installed> {
        match rename_new(staged, to) {
            Ok(()) => Ok(Installed::Yes),
            Err(_) if to.symlink_metadata().is_ok() => Ok(Installed::Occupied),
            Err(e) => Err(e).with_context(|| tr!("无法写入 {}", "cannot write {}", to.display())),
        }
    }

    /// 把目标目录移出原位置，之后别人无法再通过路径访问它，判断才有意义。
    /// 目录已经不存在时返回 `None`。
    pub fn quarantine(&mut self, target: &Path) -> Result<Option<PathBuf>> {
        let to = self.stage.join(QUARANTINE);
        self.journal.append(&Event::Quarantined)?;
        match rename_new(target, &to) {
            Ok(()) => Ok(Some(to)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 确认隔离的内容全部属于本次操作之后，将其删除。
    pub fn delete_quarantined(&self) -> Result<()> {
        Ok(remove_any(&self.stage.join(QUARANTINE))?)
    }

    /// 结束事务并丢弃暂存区。隔离的内容必须已经处理完。
    pub fn finish(self) {
        drop(self);
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        // 还有内容没得出结论时什么都不删，留给下次收尾；暂存区还在就不能删日志，
        // 否则它会变成无主的垃圾。
        // 看不清隔离区里有没有内容时，同样按有处理。
        let undecided = self.pending || exists(&self.stage.join(QUARANTINE)).unwrap_or(true);
        if undecided || remove_stage(&self.stage).is_err() {
            self.journal.keep();
        }
    }
}

/// 删除 cowwt 自己的状态，拒绝删除状态目录以外的任何东西。
pub fn discard_state(repo: &Repo, path: &Path) -> Result<()> {
    anyhow::ensure!(
        path.starts_with(repo.state_dir()),
        "refusing to delete {}",
        path.display()
    );
    Ok(remove_any(path)?)
}

/// 删除暂存区中某一项里的内容。`rel` 只能指向 `staged` 内部。
pub fn discard_staged(staged: &Path, rel: &Path) -> Result<()> {
    let inside = rel
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    anyhow::ensure!(inside, "refusing to delete {}", rel.display());
    Ok(remove_any(&staged.join(rel))?)
}

/// 把隔离的目录放回原位置。原位置已被占用时移入保留区，返回最终所在位置。
pub fn put_back(repo: &Repo, id: &str, quarantined: &Path, target: &Path) -> Result<PathBuf> {
    match rename_new(quarantined, target) {
        Ok(()) => Ok(target.to_path_buf()),
        Err(_) => recovered::keep(repo, id, target, Path::new(""), quarantined),
    }
}

/// 尚未收尾的事务数量，不含仍在运行的。
pub fn abandoned(repo: &Repo) -> usize {
    let (dead, broken) = journal::abandoned(&repo.state_dir());
    dead.len() + broken.len()
}

/// 收尾被强制终止的事务，返回需要告诉用户的事项。
pub fn recover_abandoned(repo: &Repo) -> Vec<String> {
    // 没有状态目录就没有遗留，不必为此留下锁文件。
    if !repo.state_dir().exists() {
        return Vec::new();
    }
    match enter(repo) {
        Ok(_active) => settle_all(repo),
        // 拿不到锁就无从收尾。没有遗留时这与用户要做的事无关，不为此出声。
        Err(e) if abandoned(repo) == 0 => {
            crate::ui::detail(&format!("{e:#}"));
            Vec::new()
        }
        Err(e) => vec![format!("{e:#}")],
    }
}

fn settle_all(repo: &Repo) -> Vec<String> {
    let mut notes = registration::settle_abandoned(repo);
    let (dead, broken) = journal::abandoned(&repo.state_dir());
    for journal::Broken { path, stage, error } in broken {
        if let Some(e) = error {
            let at = path.display();
            notes.push(tr!(
                "无法读取 {at}，没有收尾上次中断的操作，也没有删除任何内容；修正权限后再试: {e}",
                "cannot read {at}, so the interrupted operation was not finished and nothing was deleted; fix its permissions and try again: {e}"
            ));
            continue;
        }
        let stage = stage.map_or_else(
            || {
                let id = path.file_name().unwrap_or_default().to_string_lossy();
                tr!(
                    "名为 .cowwt-{id} 或 {id} 的目录",
                    "a directory named .cowwt-{id} or {id}"
                )
            },
            |at| at.display().to_string(),
        );
        notes.push(tr!(
            "操作日志 {0} 已损坏或不完整，没有收尾，也没有删除任何内容；相应的文件可能还在这里: {stage}",
            "the journal {0} is damaged or incomplete, so that operation was not finished and nothing was deleted; its files may still be here: {stage}",
            path.display()
        ));
    }
    for dead in dead {
        match settle(repo, &dead) {
            Ok(found) => {
                notes.extend(found);
                dead.delete();
            }
            Err(e) => notes.push(tr!(
                "未能收尾上次中断的操作，内容仍保留在 {}: {e:#}",
                "could not finish the interrupted operation; its files are still in {}: {e:#}",
                leftover(&dead.header.stage).display()
            )),
        }
    }
    notes
}

fn settle(repo: &Repo, dead: &journal::Abandoned) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let Header { stage, target } = &dead.header;
    let quarantined = stage.join(QUARANTINE);
    if exists(&quarantined)? {
        let at = put_back(repo, &dead.id, &quarantined, target)?;
        notes.push(tr!(
            "上次的回滚被终止，内容保留在 {}",
            "the last rollback was terminated; its files are kept in {}",
            at.display()
        ));
    }
    #[cfg(target_os = "macos")]
    if let Some(batch) = dead.unsettled() {
        let conflicts = crate::share::settle_abandoned(repo, &dead.id, stage, target, batch)?;
        if conflicts > 0 {
            notes.push(tr!(
                "{conflicts} 个文件在去重中断期间有两个版本，另一个版本可用 cowwt recover list 查看",
                "{conflicts} files had two versions when compact was terminated; run cowwt recover list to see the other one"
            ));
        }
    }
    // 去掉标记之后就认不出它了。
    let place = dead
        .claimed()
        .and_then(|(dir, token)| Some((registration::whereabouts(dir, token)?, dir)));
    if let Some((dir, token)) = dead.claimed() {
        registration::abandon(dir, token);
    }
    remove_stage(stage)?;
    if let Some((root, git_dir)) = place.filter(|_| dead.unusable()) {
        notes.push(tr!(
            "创建 {0} 时被强制终止，它可能缺少文件；{1}",
            "creating {0} was terminated and it may be missing files; {1}",
            root.display(),
            registration::advice(repo, git_dir)
        ));
    }
    Ok(notes)
}

/// 清理该仓库里的全部 cowwt 状态，保留区除外。`before` 在取得独占之后、删除之前执行。
///
/// 有操作正在进行，或有事务没能收尾时，什么都不删除：那里可能是唯一的一份内容。
pub fn purge(repo: &Repo, before: impl FnOnce() -> Result<()>) -> Result<()> {
    let state = repo.state_dir();
    if !state.exists() {
        return Ok(());
    }
    let _alone = active::alone(repo)?;
    before()?;
    for note in settle_all(repo) {
        crate::ui::warn(&note);
    }
    ensure!(
        !journal::any(&state)
            && is_empty(&state.join(COMPACT_STAGES))
            && is_empty(&registration::parking(repo)),
        pick(
            "还有没能收尾的操作，没有清理",
            "some operations could not be finished, so nothing was cleaned up"
        )
    );
    if is_empty(&recovered::base(repo)) {
        return discard_state(repo, &state);
    }
    // 保留区里可能是唯一一份内容，只能由用户自己删除。
    let recovered = recovered::base(repo);
    crate::ui::warn(&tr!(
        "{} 中有保留的文件，没有删除",
        "{} has kept files and was not deleted",
        recovered.display()
    ));
    for entry in std::fs::read_dir(&state)? {
        let path = entry?.path();
        if path != recovered {
            discard_state(repo, &path)?;
        }
    }
    Ok(())
}

/// 读不到内容时按非空处理。
fn is_empty(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// 收尾遗留事务并把结果告诉用户，在每个会改动工作区的命令开头调用。
pub fn tidy(repo: &Repo) {
    for note in recover_abandoned(repo) {
        crate::ui::warn(&note);
    }
    // 0.2.0 留下的标记。现在的标记在登记目录里，不需要清扫。
    let old = repo.state_dir().join("leaving");
    if old.exists() {
        let _ = discard_state(repo, &old);
    }
}
