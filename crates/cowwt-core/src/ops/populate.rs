//! 把源的内容带到新目录：先源码，后缓存。两者互不依赖，各自失败各自清理。

use crate::config::{Config, Fallback};
use crate::fs::{self, overlay, scan_tree, unique_sibling, write_atomic};
use crate::git::baseline::Baseline;
use crate::git::cmd::pipe;
use crate::git::donor::{wanted, Donor};
use crate::git::tracked::Unknown;
use crate::git::{Git, Repo};
use crate::lock::{self, FileLock};
use crate::pattern::Match;
use crate::relocate::{relocate, Cache, Move};
use crate::ui;
use anyhow::{ensure, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// 没有写时复制能力时，允许直接拷贝的单个配置文件大小上限。
const MAX_PLAIN_COPY: u64 = 1 << 20;

/// 带到新工作区的缓存。
#[derive(Debug, Default)]
pub struct CacheReport {
    pub placed: Vec<String>,
    pub files: u64,
}

impl CacheReport {
    pub fn summary(&self) -> String {
        if self.placed.is_empty() {
            return pick("无缓存", "no caches").into();
        }
        tr!("缓存 {}", "caches: {}", self.placed.join(pick("、", ", ")))
    }
}

/// 缓存放置方式。
pub enum Placement<'a> {
    /// 写时复制。
    Clone,
    /// 仅字节拷贝小文件。
    SmallFilesOnly,
    /// 目录完整字节拷贝，只用于用户显式建立叠加基线。
    FullCopy,
    /// 目录用叠加挂载共享，文件字节拷贝。
    Overlay {
        repo: &'a Repo,
    },
    Nothing,
}

impl<'a> Placement<'a> {
    /// 按能力和配置决定怎样放置缓存。
    pub fn choose(cfg: &Config, donor: &Donor, repo: &'a Repo, can_clone: bool) -> Self {
        if can_clone {
            return Self::Clone;
        }
        match cfg.fallback {
            Fallback::ReflinkOnly => Self::Nothing,
            // 叠加的下层必须不可变，因此只接受基线作为来源。
            Fallback::Overlay if donor.is_baseline() && overlay::available() => {
                Self::Overlay { repo }
            }
            Fallback::Overlay | Fallback::Auto => Self::SmallFilesOnly,
        }
    }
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

/// 缓存来源与去向。
pub struct CacheJob<'a> {
    pub src: &'a Path,
    pub dst: &'a Path,
    pub unknown: &'a [Unknown],
    /// 需要避开的其他 worktree 根目录。
    pub worktrees: &'a [PathBuf],
    pub placement: Placement<'a>,
}

/// 把命中白名单的忽略文件带到目标工作区。单项失败只影响该项。
pub fn place_caches(
    job: &CacheJob,
    cfg: &Config,
    check_ignore: &mut Command,
) -> Result<CacheReport> {
    let mut report = CacheReport::default();
    if matches!(job.placement, Placement::Nothing) {
        return Ok(report);
    }
    let items = keep_ignored(check_ignore, candidates(job.src, job.unknown, cfg))?;
    let mv = Move::new(job.src, job.dst);
    for item in items {
        crate::interrupt::check()?;
        let dst = job.dst.join(&item.rel);
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        match place_one(job, cfg, &mv, &item, &dst) {
            Ok(0) => {}
            Ok(files) => {
                report.files += files;
                report.placed.push(slashed(&item.rel));
            }
            Err(e) => {
                let _ = fs::remove_any(&dst);
                crate::interrupt::check()?;
                ui::warn(&tr!(
                    "未能带入缓存 {}: {e:#}",
                    "could not bring along the cache {}: {e:#}",
                    slashed(&item.rel)
                ));
            }
        }
    }
    Ok(report)
}

/// 返回带入的文件数，0 表示按策略跳过。
fn place_one(job: &CacheJob, cfg: &Config, mv: &Move, item: &Unknown, dst: &Path) -> Result<u64> {
    let src = job.src.join(&item.rel);
    if !item.is_dir {
        return place_file(job, mv, &src, dst);
    }
    if matches!(job.placement, Placement::SmallFilesOnly) {
        return Ok(0);
    }
    if is_building(&src) {
        ui::detail(&tr!(
            "{} 正在构建中，跳过",
            "{} is being built, skipped",
            src.display()
        ));
        return Ok(0);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let skip = |rel: &Path| {
        let full = item.rel.join(rel);
        let name = slashed(&full);
        cfg.exclude.iter().any(|p| p.matches(&name) == Match::Full)
            || job.worktrees.contains(&job.src.join(&full))
    };
    let scan = scan_tree(&src, &skip)?;
    let stats = match &job.placement {
        Placement::Clone => fs::clone_tree(&src, dst, &scan)?,
        Placement::FullCopy => fs::copy_tree(&src, dst, &scan)?,
        Placement::Overlay { repo } => {
            mount_overlay(repo, job.dst, &src, dst)?;
            fs::TreeStats {
                files: scan.files.len() as u64,
            }
        }
        Placement::SmallFilesOnly | Placement::Nothing => return Ok(0),
    };
    let fixed = relocate(
        &Cache {
            rel: &item.rel,
            dst,
            scan: &scan,
            mv,
        },
        &cfg.relocate,
    );
    match fixed {
        Ok(n) => ui::detail(&tr!(
            "{}: 重定位 {n} 处",
            "{}: {n} paths corrected",
            slashed(&item.rel)
        )),
        // 路径没改完的缓存可能反过来改动源目录，宁可不要。
        Err(e) => {
            if let Placement::Overlay { repo } = &job.placement {
                release_overlays(repo, |m| m.target == dst)?;
            }
            return Err(e.context(pick("路径重定位失败", "could not correct the paths")));
        }
    }
    // 空目录也算带入成功。
    Ok(stats.files.max(1))
}

fn place_file(job: &CacheJob, mv: &Move, src: &Path, dst: &Path) -> Result<u64> {
    let meta = src.symlink_metadata()?;
    let ft = meta.file_type();
    if !ft.is_file() && !ft.is_symlink() {
        return Ok(0);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if ft.is_symlink() {
        let target = std::fs::read_link(src)?;
        let target = mv.retarget(&target).unwrap_or(target);
        fs::make_link(src, &target, dst)?;
        return Ok(1);
    }
    if matches!(job.placement, Placement::Clone) {
        fs::clone_file(src, dst)?;
        return Ok(1);
    }
    if meta.len() > MAX_PLAIN_COPY && !matches!(job.placement, Placement::FullCopy) {
        return Ok(0);
    }
    fs::copy_file(src, dst)?;
    Ok(1)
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

fn mount_overlay(repo: &Repo, worktree: &Path, lower: &Path, target: &Path) -> Result<()> {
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
    mount.mount()?;
    let mut all = overlay::load(&state);
    all.push(mount);
    overlay::save(&state, &all)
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
        fs::remove_any(&mount.layer)?;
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

/// 彻底移除某个仓库里的 cowwt 状态。只动 `.git/cowwt`，不碰任何 worktree。
pub fn purge_state(git: &Git, common_dir: &Path) -> Result<()> {
    let repo = Repo::at(git, common_dir)?;
    ensure!(
        repo.common_dir == common_dir,
        pick("仓库位置已变化", "the repository has moved")
    );
    release_overlays(&repo, |_| true)?;
    fs::remove_any(&repo.state_dir())?;
    Ok(())
}

pub fn baseline_caches(repo: &Repo) -> Vec<String> {
    Baseline::current(repo).map_or_else(Vec::new, |b| b.caches)
}
