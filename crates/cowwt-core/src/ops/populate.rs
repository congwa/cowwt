//! 把被忽略的内容带到新目录：依赖与构建缓存来自克隆源，`.env` 这类单个文件来自主工作区。
//!
//! 每一项都先在暂存区里做完（克隆、确认源没有变化、改正路径），再不覆盖地装到最终位置。

use crate::config::{Config, Fallback};
use crate::fs::{self, overlay, scan_tree, unique_sibling, write_atomic, FileId, TreeScan};
use crate::git::baseline::Baseline;
use crate::git::cmd::pipe;
use crate::git::donor::{local_root, wanted, Donor};
use crate::git::tracked::{self, Unknown};
use crate::git::{Git, Repo, Worktree};
use crate::lock::{self, FileLock};
use crate::pattern::Match;
use crate::relocate::{relocate, Cache, Move};
use crate::txn::{self, Installed, Txn};
use crate::{checkpoint, ui};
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
    /// 装入的目录及其中的全部条目，回滚时用来识别别人后来放进去的内容。
    pub dirs: Vec<(PathBuf, HashSet<PathBuf>)>,
    /// 装入的单个文件；链接没有内容可言，同样按身份识别。
    pub singles: HashMap<PathBuf, FileId>,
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

/// 决定各类内容的来源。`selected` 是能够写时复制的源及其未跟踪条目。
pub fn sources(
    repo: &Repo,
    trees: &[Worktree],
    cfg: &Config,
    dst: &Path,
    selected: Option<(&Donor, &[Unknown])>,
) -> Result<(Option<Dirs>, Option<Local>)> {
    let scan = |d: &Donor| tracked::scan(&repo.git, d, repo.hash, &[], &repo.state_dir());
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
    let local = match (local_root(repo, trees, cfg, dst), selected) {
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
    /// 需要避开的其他 worktree 根目录。
    pub worktrees: &'a [PathBuf],
    pub dirs: Option<Dirs>,
    pub local: Option<Local>,
}

/// 把命中白名单的忽略内容带到目标工作区。单项失败只影响该项。
pub fn place_caches(
    job: &CacheJob,
    txn: &mut Txn,
    check_ignore: &mut Command,
    report: &mut CacheReport,
) -> Result<()> {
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
    for (n, item) in keep_ignored(check_ignore, items)?.into_iter().enumerate() {
        crate::interrupt::check()?;
        let name = slashed(&item.rel);
        let staged = txn.stage().join(format!("cache-{n}"));
        let done = if item.is_dir {
            place_dir(job, txn, &item.rel, &staged, report)
        } else {
            place_file(job, txn, &item.rel, &staged, report)
        };
        match done {
            Ok(Placed::Yes) if item.is_dir => report.placed.push(name),
            Ok(Placed::Yes) => {
                report.local.push(name);
                report.local_root = job.local.as_ref().map(|l| l.root.clone());
            }
            Ok(Placed::Skipped) => {}
            Ok(Placed::Occupied) => ui::warn(&tr!(
                "{name} 已存在，未带入",
                "{name} already exists and was left as it is"
            )),
            Err(e) => {
                crate::interrupt::check()?;
                ui::warn(&tr!(
                    "未能带入缓存 {name}: {e:#}",
                    "could not bring along the cache {name}: {e:#}"
                ));
            }
        }
    }
    Ok(())
}

enum Placed {
    Yes,
    /// 按策略跳过。
    Skipped,
    /// 目标位置已经有别人的内容。
    Occupied,
}

fn place_dir(
    job: &CacheJob,
    txn: &mut Txn,
    rel: &Path,
    staged: &Path,
    report: &mut CacheReport,
) -> Result<Placed> {
    let Some(dirs) = &job.dirs else {
        return Ok(Placed::Skipped);
    };
    let (src, dst) = (dirs.root.join(rel), job.dst.join(rel));
    if dst.symlink_metadata().is_ok() {
        return Ok(Placed::Occupied);
    }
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
        return Ok(Placed::Skipped);
    }
    let skip = |inner: &Path| {
        let full = rel.join(inner);
        let name = slashed(&full);
        let excluded = |p: &crate::pattern::Pattern| p.matches(&name) == Match::Full;
        job.cfg.exclude.iter().any(excluded) || job.worktrees.contains(&dirs.root.join(&full))
    };
    let mv = Move::new(&dirs.root, job.dst);
    let scan = if matches!(dirs.placement, Placement::Overlay) {
        let scan = scan_tree(&src, &skip)?;
        if !mount_overlay(job.repo, job.dst, &src, &dst)? {
            return Ok(Placed::Occupied);
        }
        if let Err(e) = correct_paths(rel, &dst, &scan, &mv, job.cfg) {
            release_overlays(job.repo, |m| m.target == dst)?;
            return Err(e);
        }
        scan
    } else {
        let scan = steady_copy(&src, staged, &skip, &dirs.placement)?;
        // 构建可能在扫描之后才开始，此时的产物同样不完整。
        if building() {
            return Ok(Placed::Skipped);
        }
        correct_paths(rel, staged, &scan, &mv, job.cfg)?;
        checkpoint::reach("add.cache-installing");
        if txn.install(staged, &dst)? == Installed::Occupied {
            return Ok(Placed::Occupied);
        }
        scan
    };
    report.files += scan.count();
    let entries = scan.files.into_iter().chain(scan.dirs);
    let entries = entries.chain(scan.links.into_iter().map(|(rel, _)| rel));
    report.dirs.push((rel.to_path_buf(), entries.collect()));
    Ok(Placed::Yes)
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

fn place_file(
    job: &CacheJob,
    txn: &mut Txn,
    rel: &Path,
    staged: &Path,
    report: &mut CacheReport,
) -> Result<Placed> {
    let Some(local) = &job.local else {
        return Ok(Placed::Skipped);
    };
    let (src, dst) = (local.root.join(rel), job.dst.join(rel));
    if dst.symlink_metadata().is_ok() {
        return Ok(Placed::Occupied);
    }
    let mut steady = false;
    for _ in 0..ATTEMPTS {
        let before = FileId::read(&src)?;
        match before.kind {
            fs::Kind::File { .. } => {
                if fs::clone_file(&src, staged).is_err() {
                    if job.cfg.fallback == Fallback::ReflinkOnly || before.size > MAX_PLAIN_COPY {
                        return Ok(Placed::Skipped);
                    }
                    fs::copy_file(&src, staged)?;
                }
            }
            fs::Kind::Symlink => {
                let target = std::fs::read_link(&src)?;
                let mv = Move::new(&local.root, job.dst);
                fs::make_link(&src, &mv.retarget(&target).unwrap_or(target), staged)?;
            }
            _ => return Ok(Placed::Skipped),
        }
        steady = FileId::read(&src)? == before;
        if steady {
            break;
        }
        txn::discard_staged(staged, Path::new(""))?;
    }
    ensure!(
        steady,
        pick(
            "文件正在被其他程序修改",
            "another program is modifying the file"
        )
    );
    checkpoint::reach("add.cache-installing");
    if txn.install(staged, &dst)? == Installed::Occupied {
        return Ok(Placed::Occupied);
    }
    report.files += 1;
    report
        .singles
        .insert(rel.to_path_buf(), FileId::read(&dst)?);
    Ok(Placed::Yes)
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
pub fn purge_state(git: &Git, common_dir: &Path) -> Result<()> {
    let repo = Repo::at(git, common_dir)?;
    ensure!(
        repo.common_dir == common_dir,
        pick("仓库位置已变化", "the repository has moved")
    );
    release_overlays(&repo, |_| true)?;
    txn::tidy(&repo);
    let kept = !txn::recovered::list(&repo).is_empty();
    if !kept {
        return txn::discard_state(&repo, &repo.state_dir());
    }
    // 保留区里可能是唯一一份内容，只能由用户自己删除。
    let recovered = txn::recovered::base(&repo);
    ui::warn(&tr!(
        "{} 中有保留的文件，没有删除",
        "{} has kept files and was not deleted",
        recovered.display()
    ));
    for entry in std::fs::read_dir(repo.state_dir())?.flatten() {
        if entry.path() != recovered {
            txn::discard_state(&repo, &entry.path())?;
        }
    }
    Ok(())
}

pub fn baseline_caches(repo: &Repo) -> Vec<String> {
    Baseline::current(repo).map_or_else(Vec::new, |b| b.caches)
}
