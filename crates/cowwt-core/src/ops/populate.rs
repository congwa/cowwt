//! 把被忽略的内容带到新目录：依赖与构建缓存来自克隆源，`.env` 这类单个文件来自主工作区。
//!
//! 每一项都先在暂存区里做完（克隆、确认源没有变化、改正路径），再不覆盖地装到最终位置。

use crate::config::{Config, Fallback};
use crate::fs::{self, overlay, scan_tree, unique_sibling, write_atomic, Anchor, FileId, TreeScan};
use crate::git::baseline::Baseline;
use crate::git::cmd::pipe;
use crate::git::donor::{local_root, wanted, Donor};
use crate::git::tracked::{self, Unknown};
use crate::git::{Git, Repo, Worktree};
use crate::lock::{self, FileLock};
use crate::pattern::Match;
use crate::relocate::{relocate, Cache, Move};
use crate::txn::{self, Installed};
use crate::{checkpoint, interrupt, ui};
use anyhow::{bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// 没有写时复制能力时，允许直接拷贝的单个配置文件大小上限。
const MAX_PLAIN_COPY: u64 = 1 << 20;
/// 源的内容在克隆期间发生变化时，总共尝试的次数。
const ATTEMPTS: usize = 2;

/// 带到新工作区的内容。
#[derive(Debug, Default)]
pub struct CacheReport {
    pub placed: Vec<String>,
    /// 带入的单个文件及其来源工作区。
    pub local: Vec<String>,
    pub local_root: Option<PathBuf>,
    pub files: u64,
}

impl CacheReport {
    pub fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.local.is_empty()
    }

    pub fn summary(&self) -> String {
        let sep = pick("、", ", ");
        let mut out = if self.placed.is_empty() {
            pick("无缓存", "no caches").into()
        } else {
            tr!("缓存 {}", "caches: {}", self.placed.join(sep))
        };
        if let Some(root) = self.local_root.as_ref().filter(|_| !self.local.is_empty()) {
            out += &tr!(
                "，本地配置 {}（取自 {}）",
                ", local config: {} (from {})",
                self.local.join(sep),
                root.display()
            );
        }
        out
    }
}

/// 目录型缓存的放置方式。
pub enum Placement {
    /// 写时复制。
    Clone,
    /// 完整字节拷贝，只用于用户显式建立叠加基线。
    FullCopy,
    /// 叠加挂载共享。
    Overlay,
}

/// 依赖与构建缓存的来源。
pub struct Dirs {
    pub root: PathBuf,
    pub unknown: Vec<Unknown>,
    pub placement: Placement,
}

/// 单个文件的来源。
pub struct Local {
    pub root: PathBuf,
    pub unknown: Vec<Unknown>,
}

/// 决定各类内容的来源。`selected` 是能够写时复制的源及其未跟踪条目，
/// `here` 是用户执行命令时所在的目录。
pub fn sources(
    repo: &Repo,
    trees: &[Worktree],
    cfg: &Config,
    dst: &Path,
    here: Option<&Path>,
    selected: Option<(&Donor, &[Unknown])>,
) -> Result<(Option<Dirs>, Option<Local>)> {
    let scan = |d: &Donor| tracked::scan(&repo.git, d, repo.hash, None, &repo.state_dir());
    let dirs = match selected {
        Some((donor, unknown)) => Some(Dirs {
            root: donor.root.clone(),
            unknown: unknown.to_vec(),
            placement: Placement::Clone,
        }),
        // 叠加的下层必须不可变，因此只接受基线作为来源。
        None if cfg.fallback == Fallback::Overlay && overlay::available() => {
            match Baseline::current(repo) {
                Some(b) => {
                    let donor = Donor::from_baseline(repo, &b);
                    Some(Dirs {
                        unknown: scan(&donor)?.unknown().to_vec(),
                        root: donor.root,
                        placement: Placement::Overlay,
                    })
                }
                None => None,
            }
        }
        None => None,
    };
    let local = match (local_root(trees, cfg, dst, here), selected) {
        (Some(root), Some((donor, unknown))) if donor.root == root => Some(Local {
            root,
            unknown: unknown.to_vec(),
        }),
        (Some(root), _) => trees
            .iter()
            .find(|w| w.root == root)
            .and_then(Donor::from_worktree)
            .map(|d| scan(&d))
            .transpose()?
            .map(|s| Local {
                root,
                unknown: s.unknown().to_vec(),
            }),
        (None, _) => None,
    };
    Ok((dirs, local))
}

fn slashed(rel: &Path) -> String {
    let parts: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// 从源的未跟踪条目中挑出命中白名单的缓存；必要时深入未跟踪目录查找锚定模式。
fn candidates(root: &Path, unknown: &[Unknown], cfg: &Config) -> Vec<Unknown> {
    let mut out = Vec::new();
    let mut queue: Vec<Unknown> = unknown.to_vec();
    while let Some(item) = queue.pop() {
        let rel = slashed(&item.rel);
        if wanted(&rel, cfg) {
            out.push(item);
            continue;
        }
        let may_contain = item.is_dir
            && item.rel.file_name() != Some(".git".as_ref())
            && cfg
                .include
                .iter()
                .any(|p| !p.is_floating() && p.matches(&rel) == Match::Prefix);
        if !may_contain {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root.join(&item.rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            queue.push(Unknown {
                rel: item.rel.join(entry.file_name()),
                is_dir: entry.file_type().is_ok_and(|t| t.is_dir()),
            });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

/// 只保留按目标工作区规则确实被忽略的条目，否则它们会变成新工作区里的未跟踪文件。
fn keep_ignored(check_ignore: &mut Command, items: Vec<Unknown>) -> Result<Vec<Unknown>> {
    if items.is_empty() {
        return Ok(items);
    }
    // 目录要带结尾斜杠，这样即使目标中还不存在，`node_modules/` 这类规则也能匹配。
    let name = |u: &Unknown| slashed(&u.rel) + if u.is_dir { "/" } else { "" };
    let input: String = items.iter().map(|u| name(u) + "\0").collect();
    let out = pipe(
        check_ignore.args(["check-ignore", "-z", "--stdin"]),
        input.into_bytes(),
        &[0, 1],
    )?;
    let ignored: std::collections::HashSet<&[u8]> = out.split(|&b| b == 0).collect();
    Ok(items
        .into_iter()
        .filter(|u| ignored.contains(name(u).as_bytes()))
        .collect())
}

/// 来源与去向。
pub struct CacheJob<'a> {
    pub repo: &'a Repo,
    pub cfg: &'a Config,
    pub dst: &'a Path,
    /// 源码所在的目录，与其中已有内容重名的缓存不带入。
    pub present: &'a Path,
    /// 需要避开的其他 worktree 根目录。
    pub worktrees: &'a [PathBuf],
    pub dirs: Option<Dirs>,
    pub local: Option<Local>,
}

/// 已在暂存区里准备好、可以直接装入的一项。
pub struct Ready {
    rel: PathBuf,
    count: u64,
    how: How,
}

enum How {
    /// 改名装入。
    Install(PathBuf),
    /// 挂载之后再改正路径。
    Mount(TreeScan),
}

/// 在暂存区里备好命中白名单的忽略内容，不触碰目标工作区。单项失败只影响该项。
pub fn prepare_caches(
    job: &CacheJob,
    stage: &Path,
    check_ignore: &mut Command,
) -> Result<Vec<Ready>> {
    let mut items = Vec::new();
    if let Some(d) = &job.dirs {
        let found = candidates(&d.root, &d.unknown, job.cfg);
        items.extend(found.into_iter().filter(|u| u.is_dir));
    }
    if let Some(l) = &job.local {
        let found = candidates(&l.root, &l.unknown, job.cfg);
        items.extend(found.into_iter().filter(|u| !u.is_dir));
    }
    checkpoint::reach("add.caching");
    let mut ready = Vec::new();
    for (n, item) in keep_ignored(check_ignore, items)?.into_iter().enumerate() {
        interrupt::check()?;
        if job.present.join(&item.rel).symlink_metadata().is_ok() {
            occupied(&item.rel);
            continue;
        }
        let staged = stage.join(format!("cache-{n}"));
        let done = if item.is_dir {
            prepare_dir(job, &item.rel, staged)
        } else {
            prepare_file(job, &item.rel, staged)
        };
        match done {
            Ok(found) => ready.extend(found),
            Err(e) => failed(&item.rel, &e)?,
        }
    }
    Ok(ready)
}

/// 把备好的内容装入目标目录。只剩改名，不响应中断：别的程序随时可能改动已经装入的内容，
/// 不能再撤回。缓存里写的是目标原来的路径，目录一旦不在那里就停下，返回 `false`。
pub fn install_caches(
    job: &CacheJob,
    ready: Vec<Ready>,
    target: &Anchor,
    report: &mut CacheReport,
) -> Result<bool> {
    let _shield = interrupt::shield();
    for item in ready {
        checkpoint::reach("add.cache-installing");
        if !target.in_place() {
            return Ok(false);
        }
        let name = slashed(&item.rel);
        let is_file = matches!(&item.how, How::Install(at) if !at.is_dir() || at.is_symlink());
        let installed = match item.how {
            How::Install(staged) => txn::install_at(target, &staged, &item.rel),
            How::Mount(scan) => mount_dir(job, &item.rel, &scan),
        };
        match installed {
            Ok(Installed::Yes) => {
                report.files += item.count;
                if is_file {
                    report.local.push(name);
                    report.local_root = job.local.as_ref().map(|l| l.root.clone());
                } else {
                    report.placed.push(name);
                }
            }
            Ok(Installed::Occupied) => occupied(&item.rel),
            Err(e) => failed(&item.rel, &e)?,
        }
        checkpoint::reach("add.cache-installed");
    }
    Ok(target.in_place())
}

fn occupied(rel: &Path) {
    let name = slashed(rel);
    ui::warn(&tr!(
        "{name} 已存在，未带入",
        "{name} already exists and was left as it is"
    ));
}

fn failed(rel: &Path, e: &anyhow::Error) -> Result<()> {
    interrupt::check()?;
    let name = slashed(rel);
    ui::warn(&tr!(
        "未能带入缓存 {name}: {e:#}",
        "could not bring along the cache {name}: {e:#}"
    ));
    Ok(())
}

/// 按策略跳过时返回 `None`。
fn prepare_dir(job: &CacheJob, rel: &Path, staged: PathBuf) -> Result<Option<Ready>> {
    let Some(dirs) = &job.dirs else {
        return Ok(None);
    };
    let src = dirs.root.join(rel);
    let building = || {
        let found = is_building(&src);
        if found {
            ui::detail(&tr!(
                "{} 正在构建中，跳过",
                "{} is being built, skipped",
                src.display()
            ));
        }
        found
    };
    if building() {
        return Ok(None);
    }
    let skip = |inner: &Path| {
        let full = rel.join(inner);
        let name = slashed(&full);
        let excluded = |p: &crate::pattern::Pattern| p.matches(&name) == Match::Full;
        job.cfg.exclude.iter().any(excluded) || job.worktrees.contains(&dirs.root.join(&full))
    };
    let ready = |count, how| Ready {
        rel: rel.to_path_buf(),
        count,
        how,
    };
    if matches!(dirs.placement, Placement::Overlay) {
        let scan = scan_tree(&src, &skip)?;
        return Ok(Some(ready(scan.count(), How::Mount(scan))));
    }
    let scan = steady_copy(&src, &staged, &skip, &dirs.placement)?;
    // 构建可能在扫描之后才开始，此时的产物同样不完整。
    if building() {
        return Ok(None);
    }
    let mv = Move::new(&dirs.root, job.dst);
    correct_paths(rel, &staged, &scan, &mv, job.cfg)?;
    Ok(Some(ready(scan.count(), How::Install(staged))))
}

fn mount_dir(job: &CacheJob, rel: &Path, scan: &TreeScan) -> Result<Installed> {
    let Some(dirs) = &job.dirs else {
        return Ok(Installed::Occupied);
    };
    let (src, dst) = (dirs.root.join(rel), job.dst.join(rel));
    if !mount_overlay(job.repo, job.dst, &src, &dst)? {
        return Ok(Installed::Occupied);
    }
    let mv = Move::new(&dirs.root, job.dst);
    if let Err(e) = correct_paths(rel, &dst, scan, &mv, job.cfg) {
        release_overlays(job.repo, |m| m.target == dst)?;
        return Err(e);
    }
    Ok(Installed::Yes)
}

/// 克隆整个目录，并确认期间源没有变化：否则得到的可能是几个时刻混在一起的内容。
fn steady_copy(
    src: &Path,
    staged: &Path,
    skip: &(dyn Fn(&Path) -> bool + Sync),
    placement: &Placement,
) -> Result<TreeScan> {
    let mut before = scan_tree(src, skip)?;
    for attempt in 1..=ATTEMPTS {
        let copied = match placement {
            Placement::FullCopy => fs::copy_tree(src, staged, &before),
            _ => fs::clone_tree(src, staged, &before),
        };
        checkpoint::reach(if attempt == 1 {
            "add.cache-cloned"
        } else {
            "add.cache-recloned"
        });
        let after = scan_tree(src, skip)?;
        let steady = same_tree(&before, &after);
        match copied {
            Ok(()) if steady => return Ok(before),
            Err(e) if steady || attempt == ATTEMPTS => return Err(e),
            _ => txn::discard_staged(staged, Path::new(""))?,
        }
        before = after;
    }
    bail!(pick(
        "源目录正在被其他程序修改",
        "another program is modifying the source directory"
    ))
}

fn same_tree(a: &TreeScan, b: &TreeScan) -> bool {
    let links = |t: &TreeScan| -> HashSet<(PathBuf, PathBuf)> { t.links.iter().cloned().collect() };
    let files: HashMap<&Path, &FileId> = a.files.iter().map(PathBuf::as_path).zip(&a.ids).collect();
    a.dirs == b.dirs
        && a.files.len() == b.files.len()
        && b.files
            .iter()
            .zip(&b.ids)
            .all(|(rel, id)| files.get(rel.as_path()) == Some(&id))
        && links(a) == links(b)
}

/// 路径没改完的缓存可能反过来改动源目录，宁可不要。
fn correct_paths(rel: &Path, at: &Path, scan: &TreeScan, mv: &Move, cfg: &Config) -> Result<()> {
    let n = relocate(&Cache { rel, at, scan, mv }, &cfg.relocate)
        .with_context(|| pick("路径重定位失败", "could not correct the paths"))?;
    ui::detail(&tr!(
        "{}: 重定位 {n} 处",
        "{}: {n} paths corrected",
        slashed(rel)
    ));
    Ok(())
}

/// 按策略跳过时返回 `None`。
fn prepare_file(job: &CacheJob, rel: &Path, staged: PathBuf) -> Result<Option<Ready>> {
    let Some(local) = &job.local else {
        return Ok(None);
    };
    let src = local.root.join(rel);
    let mut steady = false;
    for _ in 0..ATTEMPTS {
        let before = FileId::read(&src)?;
        match before.kind {
            fs::Kind::File { .. } => {
                if fs::clone_file(&src, &staged).is_err() {
                    if job.cfg.fallback == Fallback::ReflinkOnly || before.size > MAX_PLAIN_COPY {
                        return Ok(None);
                    }
                    fs::copy_file(&src, &staged)?;
                }
            }
            fs::Kind::Symlink => {
                let target = std::fs::read_link(&src)?;
                let mv = Move::new(&local.root, job.dst);
                fs::make_link(&src, &mv.retarget(&target).unwrap_or(target), &staged)?;
            }
            _ => return Ok(None),
        }
        steady = FileId::read(&src)? == before;
        if steady {
            break;
        }
        txn::discard_staged(&staged, Path::new(""))?;
    }
    ensure!(
        steady,
        pick(
            "文件正在被其他程序修改",
            "another program is modifying the file"
        )
    );
    Ok(Some(Ready {
        rel: rel.to_path_buf(),
        count: 1,
        how: How::Install(staged),
    }))
}

/// cargo 构建期间会独占锁文件；此时复制 target 会得到写到一半的产物。
fn is_building(dir: &Path) -> bool {
    const LOCKS: [&str; 2] = [".cargo-lock", ".cargo-build-lock"];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    dir.join(".rustc_info.json").exists()
        && entries
            .flatten()
            .any(|e| LOCKS.iter().any(|l| lock::is_held(&e.path().join(l))))
}

fn overlay_lock(repo: &Repo) -> Result<FileLock> {
    Ok(FileLock::exclusive(&repo.state_dir().join("overlay.lock"))?)
}

/// 目标位置已经有别人的内容时返回 `false`。
fn mount_overlay(repo: &Repo, worktree: &Path, lower: &Path, target: &Path) -> Result<bool> {
    let state = repo.state_dir();
    let _guard = overlay_lock(repo)?;
    let layers = state.join("overlay");
    std::fs::create_dir_all(&layers)?;
    let mount = overlay::Mount {
        worktree: worktree.to_path_buf(),
        target: target.to_path_buf(),
        lower: lower.to_path_buf(),
        layer: unique_sibling(&layers.join("layer")),
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 由自己建立挂载点，已经存在就说明不是本次操作的。
    match std::fs::create_dir(target) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        other => other?,
    }
    mount.mount()?;
    let mut all = overlay::load(&state);
    all.push(mount);
    overlay::save(&state, &all)?;
    Ok(true)
}

/// 卸载并清理符合条件的叠加挂载。
pub fn release_overlays(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    if overlay::load(&repo.state_dir()).is_empty() {
        return Ok(0);
    }
    let _active = txn::enter(repo)?;
    release(repo, matches)
}

/// 调用方须阻止状态目录被清理。
fn release(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    let state = repo.state_dir();
    if overlay::load(&state).is_empty() {
        return Ok(0);
    }
    let _guard = overlay_lock(repo)?;
    let (gone, kept): (Vec<_>, Vec<_>) =
        overlay::load(&state).into_iter().partition(|m| matches(m));
    for mount in &gone {
        mount.unmount()?;
        txn::discard_state(repo, &mount.layer)?;
    }
    overlay::save(&state, &kept)?;
    Ok(gone.len())
}

/// 仍被挂载引用的下层目录。
pub fn overlays_in_use(repo: &Repo) -> Vec<PathBuf> {
    overlay::load(&repo.state_dir())
        .into_iter()
        .map(|m| m.lower)
        .collect()
}

/// 登记拥有 cowwt 状态的仓库，供卸载时逐一清理。
pub fn register_repo(repo: &Repo) -> Result<()> {
    let file = registry_file();
    let _guard = FileLock::exclusive(&file.with_extension("lock"))?;
    let mut all = registered_repos();
    if !all.contains(&repo.common_dir) {
        all.push(repo.common_dir.clone());
        write_atomic(&file, &serde_json::to_vec_pretty(&all)?)?;
    }
    Ok(())
}

pub fn registered_repos() -> Vec<PathBuf> {
    std::fs::read(registry_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn registry_file() -> PathBuf {
    crate::config::home().join("repos.json")
}

/// 移除某个仓库里的 cowwt 状态，保留区除外。只动 `.git/cowwt`，不碰任何 worktree。
/// 有操作正在进行或没能收尾时返回错误，什么都不删。
pub fn purge_state(git: &Git, common_dir: &Path) -> Result<()> {
    let repo = Repo::at(git, common_dir)?;
    ensure!(
        repo.common_dir == common_dir,
        pick("仓库位置已变化", "the repository has moved")
    );
    txn::purge(&repo, || release(&repo, |_| true).map(drop))
}

pub fn baseline_caches(repo: &Repo) -> Vec<String> {
    Baseline::current(repo).map_or_else(Vec::new, |b| b.caches)
}
