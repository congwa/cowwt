//! 面向 worktree 的显式命令。

use crate::cli::{BaselineAction, CompactArgs, OverlayAction};
use anyhow::{bail, Context, Result};
use cowwt_core::config::{Config, Mode};
use cowwt_core::fs::{canonical, overlay};
use cowwt_core::git::args::AddArgs;
use cowwt_core::git::baseline::Baseline;
use cowwt_core::git::cmd::succeeds;
use cowwt_core::git::{Git, Repo};
use cowwt_core::ops::add::{config_root, Outcome};
use cowwt_core::ops::{self, stats as usage};
use cowwt_core::ui::human_bytes;
use std::ffi::OsString;
use std::path::PathBuf;

fn open() -> Result<(Repo, Config)> {
    let git = Git::discover(&[])?;
    let repo = Repo::at(&git, &std::env::current_dir()?)?;
    let cfg = Config::load(config_root(&repo).as_deref());
    Ok((repo, cfg))
}

fn finish(git: &Git, outcome: Outcome, verb: &str, args: &[OsString]) -> Result<i32> {
    match outcome {
        Outcome::Done(code) => Ok(code),
        Outcome::PassThrough => {
            let mut full: Vec<OsString> = vec!["worktree".into(), verb.into()];
            full.extend_from_slice(args);
            let mut native =
                cowwt_git_shim::handover_command(&full).context("在 PATH 中找不到真实的 git")?;
            ops::add::hand_over(git, &mut native)
        }
    }
}

pub fn add(args: &[OsString], mode: Option<Mode>) -> Result<i32> {
    let git = Git::discover(&[])?;
    let mut args = args.to_vec();
    if AddArgs::parse(&args).is_none() {
        if let Some(path) = default_path(&args)? {
            eprintln!("cowwt: 工作区位置 {}", path.display());
            args.push(path.into());
        }
    }
    let outcome = ops::add::run(&git, &args, mode)?;
    finish(&git, outcome, "add", &args)
}

/// 只给了分支名而没有路径时，按配置模板推导位置。
fn default_path(args: &[OsString]) -> Result<Option<PathBuf>> {
    let mut probe = args.to_vec();
    probe.push("placeholder".into());
    let branch = match AddArgs::parse(&probe) {
        Some(AddArgs {
            branch: Some(b),
            commitish: None,
            ..
        }) => b,
        _ => return Ok(None),
    };
    let (repo, cfg) = open()?;
    let base = config_root(&repo).unwrap_or_else(|| repo.common_dir.clone());
    let name = base
        .file_name()
        .context("无法确定仓库目录名")?
        .to_string_lossy();
    let relative = cfg
        .worktree_dir
        .replace("{repo}", name.trim_end_matches(".git"))
        .replace("{branch}", &branch.to_string_lossy().replace('/', "-"));
    // 逐段规范化 `..`，得到干净的绝对路径。
    let mut out = PathBuf::new();
    for part in base.join(relative).components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    Ok(Some(out))
}

pub fn remove(args: &[OsString], warm: Option<bool>) -> Result<i32> {
    let git = Git::discover(&[])?;
    finish(&git, ops::remove::run(&git, args, warm)?, "remove", args)
}

pub fn prune(args: &[OsString]) -> Result<i32> {
    let git = Git::discover(&[])?;
    finish(&git, ops::remove::prune(&git, args)?, "prune", args)
}

pub fn compact(args: &CompactArgs) -> Result<i32> {
    let (repo, cfg) = open()?;
    let trees: Vec<_> = repo.worktrees()?.into_iter().filter(|w| !w.bare).collect();
    let (reference, rest) = trees.split_first().context("仓库没有工作区")?;
    let chosen: Vec<_> = if args.all {
        rest.iter().collect()
    } else {
        let here = match &args.path {
            Some(p) => canonical(p),
            None => canonical(&std::env::current_dir()?),
        };
        // 允许在工作区的子目录里执行。
        let hit = trees
            .iter()
            .filter(|w| here.starts_with(canonical(&w.root)))
            .max_by_key(|w| w.root.as_os_str().len())
            .with_context(|| format!("{} 不在该仓库的任何工作区内", here.display()))?;
        if hit.root == reference.root {
            bail!("主工作区是共享的参照物，请指定其他工作区或使用 --all");
        }
        vec![hit]
    };
    cowwt_core::interrupt::install();
    let mut failed = false;
    for tree in chosen {
        match ops::compact::run(&repo, &cfg, tree, reference, !args.tracked_only) {
            Ok(r) => println!(
                "{}: 新共享 {} 个文件（{}），原已共享 {} 个",
                tree.root.display(),
                r.linked,
                human_bytes(r.saved),
                r.already_shared
            ),
            Err(e) => {
                failed = true;
                eprintln!("{}: {e:#}", tree.root.display());
            }
        }
    }
    Ok(i32::from(failed))
}

pub fn baseline(action: BaselineAction) -> Result<i32> {
    let (repo, cfg) = open()?;
    match action {
        BaselineAction::Refresh { from, fetch } => {
            if fetch && !succeeds(repo.git_cmd().args(["fetch", "--quiet", "origin"])) {
                bail!("无法从 origin 获取更新");
            }
            cowwt_core::interrupt::install();
            let b = ops::baseline::refresh(&repo, &cfg, from.as_deref())?;
            show_baseline(&repo, &b);
        }
        BaselineAction::Status => match Baseline::current(&repo) {
            Some(b) => show_baseline(&repo, &b),
            None => println!("尚未建立热基线，可运行 cowwt baseline refresh"),
        },
        BaselineAction::Clear => {
            let existed = ops::baseline::clear(&repo)?;
            println!(
                "{}",
                if existed {
                    "已删除热基线"
                } else {
                    "没有热基线"
                }
            );
        }
    }
    Ok(0)
}

fn show_baseline(repo: &Repo, b: &Baseline) {
    println!("提交: {}", b.commit);
    println!("位置: {}", b.tree(repo).display());
    println!(
        "缓存: {}",
        if b.caches.is_empty() {
            "无".into()
        } else {
            b.caches.join("、")
        }
    );
}

pub fn overlay(action: &OverlayAction) -> Result<i32> {
    let (repo, _) = open()?;
    let mounts = overlay::load(&repo.state_dir());
    if mounts.is_empty() {
        println!("没有登记的缓存挂载");
    }
    for m in &mounts {
        let mut active = m.is_mounted();
        if matches!(action, OverlayAction::Remount) && !active && m.worktree.is_dir() {
            m.mount()?;
            active = true;
        }
        let state = if active { "已挂载" } else { "未挂载" };
        println!("{state}  {}", m.target.display());
    }
    Ok(0)
}

pub fn stats() -> Result<i32> {
    let (repo, _) = open()?;
    if !usage::measurable() {
        println!("当前平台无法查询数据块位置，只显示逻辑大小");
    }
    let rows = usage::collect(&repo)?;
    let (mut logical, mut shared) = (0, 0);
    for r in &rows {
        logical += r.logical;
        shared += r.shared;
        println!(
            "{:>10}  共享 {:>10}  {:>8} 个文件  {}{}",
            human_bytes(r.logical),
            human_bytes(r.shared),
            r.files,
            r.root.display(),
            if r.baseline { "（热基线）" } else { "" }
        );
    }
    println!(
        "合计 {}，其中 {} 为共享（按文件首个数据块估算）",
        human_bytes(logical),
        human_bytes(shared)
    );
    Ok(0)
}
