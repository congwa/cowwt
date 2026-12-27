//! 面向 worktree 的显式命令。

use crate::cli::{BaselineAction, CompactArgs, OverlayAction};
use anyhow::{bail, Context, Result};
use cowwt_core::config::Config;
use cowwt_core::facts::baseline::{self, Record};
use cowwt_core::fs::{canonical, overlay};
use cowwt_core::git::args::AddArgs;
use cowwt_core::git::cmd::succeeds;
use cowwt_core::git::{Git, Repo};
use cowwt_core::ops::add::{config_root, Outcome, Overrides};
use cowwt_core::ops::baseline::{Next, Refreshed, Status};
use cowwt_core::ops::compact::{Options, Report};
use cowwt_core::ops::{self, stats as usage};
use cowwt_core::ui::{human_bytes, list};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::ffi::OsString;
use std::path::PathBuf;

pub(super) fn open() -> Result<(Repo, Config)> {
    let git = Git::discover(&[])?;
    let repo = Repo::at(&git, &std::env::current_dir()?)?;
    let cfg = Config::load(config_root(&repo).as_deref());
    Ok((repo, cfg))
}

fn finish(git: &Git, outcome: Outcome, verb: &str, args: &[OsString]) -> Result<i32> {
    match outcome {
        Outcome::Done(code) | Outcome::Failed(code) => Ok(code),
        Outcome::PassThrough => {
            let mut full: Vec<OsString> = vec!["worktree".into(), verb.into()];
            full.extend_from_slice(args);
            let mut native = cowwt_git_shim::handover_command(&full).with_context(|| {
                pick(
                    "在 PATH 中找不到真实的 git",
                    "cannot find the real git in PATH",
                )
            })?;
            ops::add::hand_over(git, &mut native)
        }
    }
}

pub fn add(args: &[OsString], overrides: Overrides) -> Result<i32> {
    let git = Git::discover(&[])?;
    let mut args = args.to_vec();
    if AddArgs::parse(&args).is_none() {
        if let Some(path) = default_path(&args)? {
            eprintln!(
                "{}",
                tr!(
                    "cowwt: 工作区位置 {}",
                    "cowwt: worktree location {}",
                    path.display()
                )
            );
            args.push(path.into());
        }
    }
    let outcome = ops::add::run(&git, &args, overrides)?;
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
        .with_context(|| {
            pick(
                "无法确定仓库目录名",
                "cannot determine the repository directory name",
            )
        })?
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
    let (reference, rest) = trees
        .split_first()
        .with_context(|| pick("仓库没有工作区", "the repository has no worktree"))?;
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
            .with_context(|| {
                tr!(
                    "{} 不在该仓库的任何工作区内",
                    "{} is not inside any worktree of this repository",
                    here.display()
                )
            })?;
        if hit.root == reference.root {
            bail!(pick("主工作区是共享的参照物，请指定其他工作区或使用 --all", "the main worktree is the reference for sharing. Choose another worktree or use --all"));
        }
        vec![hit]
    };
    cowwt_core::interrupt::install();
    let options = Options {
        caches: !args.tracked_only,
        fast: args.fast,
        dry_run: args.dry_run,
    };
    let (mut failed, mut conflicts) = (false, 0);
    ops::compact::run(&repo, &cfg, reference, &chosen, options, |tree, result| {
        let root = tree.root.display();
        match result {
            Ok(r) => {
                println!("{root}: {}", describe(&r, args.dry_run));
                for e in &r.errors {
                    eprintln!("  {e}");
                }
                for dir in &r.unreadable {
                    eprintln!(
                        "  {}",
                        tr!("无法读取，已跳过: {dir}", "cannot read, skipped: {dir}")
                    );
                }
                failed |= !r.errors.is_empty();
                conflicts += r.conflicts;
            }
            Err(e) => {
                failed = true;
                eprintln!("{root}: {e:#}");
            }
        }
    })?;
    if conflicts > 0 {
        eprintln!(
            "{}",
            tr!(
                "{conflicts} 个文件在处理期间出现了两个版本：一个留在原处，另一个已保留，两个都可能含有新的改动，运行 cowwt recover list 查看",
                "{conflicts} files ended up with two versions while being processed. One is in place and the other was kept, and either may hold new changes; run cowwt recover list to see it"
            )
        );
    }
    Ok(match (failed, conflicts) {
        (true, _) => 1,
        (_, 0) => 0,
        _ => EXIT_CONFLICTS,
    })
}

/// 有文件进入保留区时的退出码。
const EXIT_CONFLICTS: i32 = 3;

fn describe(r: &Report, dry_run: bool) -> String {
    let mut out = if dry_run {
        let (files, bytes) = r.pending;
        tr!(
            "将比较 {files} 个文件（{}），已共享 {} 个",
            "{files} files to compare ({}), {} already shared",
            human_bytes(bytes),
            r.already
        )
    } else {
        tr!(
            "新共享 {} 个文件（{}），原已共享 {} 个",
            "{} files newly shared ({}), {} already shared",
            r.shared,
            human_bytes(r.saved),
            r.already
        )
    };
    let others = [
        (r.different, pick("内容不同", "different")),
        (r.busy, pick("使用中", "in use")),
        (r.unsupported, pick("不支持", "unsupported")),
        (r.conflicts, pick("冲突", "conflicts")),
    ];
    for (n, name) in others.into_iter().filter(|(n, _)| *n > 0) {
        out += &tr!("，{name} {n} 个", ", {n} {name}");
    }
    out
}

pub fn baseline(action: BaselineAction) -> Result<i32> {
    let (repo, cfg) = open()?;
    match action {
        BaselineAction::Refresh { from, fetch } => {
            if fetch && !succeeds(repo.git_cmd().args(["fetch", "--quiet", "origin"])) {
                bail!(pick(
                    "无法从 origin 获取更新",
                    "cannot fetch updates from origin"
                ));
            }
            cowwt_core::interrupt::install();
            show_refreshed(
                &repo,
                &ops::baseline::refresh(&repo, &cfg, from.as_deref())?,
            );
        }
        BaselineAction::Status => match ops::baseline::status(&repo, &cfg)? {
            Some(status) => show_status(&repo, &status),
            None => println!(
                "{}",
                pick(
                    "尚未建立热基线，可运行 cowwt baseline refresh",
                    "No warm baseline yet. Run cowwt baseline refresh to create one"
                )
            ),
        },
        BaselineAction::Clear => {
            let cleared = ops::baseline::clear(&repo)?;
            println!(
                "{}",
                if cleared.existed {
                    pick("已删除热基线", "Warm baseline deleted")
                } else {
                    pick("没有热基线", "No warm baseline")
                }
            );
            if cleared.left > 0 {
                println!(
                    "{}",
                    tr!(
                        "还有 {} 代正在被读取或挂载，放开之后由下一次 remove、prune、compact 或 baseline refresh 清理",
                        "{} generation(s) are still being read or mounted; once released, the next remove, prune, compact or baseline refresh cleans them up",
                        cleared.left
                    )
                );
            }
        }
    }
    Ok(0)
}

fn show_refreshed(repo: &Repo, done: &Refreshed) {
    let (record, outcome) = match done {
        Refreshed::Switched {
            record,
            from: Some(from),
            ..
        } => (
            record,
            tr!(
                "已更新热基线，缓存取自 {}",
                "Warm baseline updated with the caches of {}",
                from.display()
            ),
        ),
        Refreshed::Switched { record, .. } => (
            record,
            pick(
                "已更新热基线的源码，沿用当前的缓存",
                "Updated the source files of the warm baseline and kept its current caches",
            )
            .into(),
        ),
        Refreshed::UpToDate(record) => (
            record,
            pick(
                "热基线已是最新，没有重建",
                "The warm baseline is already up to date, so it was not rebuilt",
            )
            .into(),
        ),
    };
    println!("{outcome}");
    if let Refreshed::Switched {
        worse: Some(worse), ..
    } = done
    {
        println!(
            "{}",
            tr!(
                "与原来的热基线相比: {worse}",
                "Compared with the previous warm baseline: {worse}"
            )
        );
    }
    show_baseline(repo, record);
}

fn show_status(repo: &Repo, status: &Status) {
    show_baseline(repo, &status.record);
    let next = match &status.next {
        Next::Switch(from) => tr!(
            "换成 {} 的缓存",
            "switches to the caches of {}",
            from.display()
        ),
        Next::FollowSource => pick(
            "源码跟上默认分支，沿用当前的缓存",
            "brings the source files up to the default branch and keeps the current caches",
        )
        .into(),
        Next::UpToDate => pick("已是最新，不重建", "already up to date, nothing to rebuild").into(),
        Next::Nothing(why) => tr!("不更新: {why}", "no update: {why}"),
    };
    println!(
        "{}",
        tr!(
            "执行 baseline refresh: {next}",
            "On baseline refresh: {next}"
        )
    );
    if status.others.is_empty() {
        return;
    }
    println!(
        "{}",
        pick("没有选用的工作区:", "Worktrees that would not be used:")
    );
    for (root, why) in &status.others {
        println!("  {}: {why}", root.display());
    }
    println!(
        "{}",
        pick(
            "要以某个工作区为准，运行 cowwt baseline refresh --from <工作区>；不再需要现有的缓存，运行 cowwt baseline clear",
            "To rebuild from a particular worktree, run cowwt baseline refresh --from <WORKTREE>. To discard the current caches, run cowwt baseline clear",
        )
    );
}

fn show_baseline(repo: &Repo, record: &Record) {
    println!("{}", tr!("提交: {}", "Commit: {}", record.commit));
    if let Some(tree) = baseline::tree(repo) {
        println!("{}", tr!("位置: {}", "Location: {}", tree.display()));
    }
    let names = record.names();
    println!(
        "{}",
        tr!(
            "缓存: {}",
            "Caches: {}",
            if names.is_empty() {
                pick("无", "none").into()
            } else {
                list(&names)
            }
        )
    );
}

pub fn overlay(action: &OverlayAction) -> Result<i32> {
    let (repo, _) = open()?;
    let mounts = overlay::load(&repo.state_dir());
    if mounts.is_empty() {
        println!(
            "{}",
            pick("没有登记的缓存挂载", "No registered cache mounts")
        );
    }
    for m in &mounts {
        let mut active = m.is_mounted();
        if matches!(action, OverlayAction::Remount) && !active && m.worktree.is_dir() {
            m.mount()?;
            active = true;
        }
        let state = if active {
            pick("已挂载", "mounted")
        } else {
            pick("未挂载", "not mounted")
        };
        println!("{state}  {}", m.target.display());
    }
    Ok(0)
}

pub fn stats() -> Result<i32> {
    let (repo, _) = open()?;
    if !usage::measurable() {
        println!(
            "{}",
            pick(
                "当前平台无法查询数据块位置，只显示逻辑大小",
                "This platform cannot report block locations, so only logical sizes are shown"
            )
        );
    }
    let rows = usage::collect(&repo)?;
    let (mut logical, mut shared) = (0, 0);
    for r in &rows {
        logical += r.logical;
        shared += r.shared;
        println!(
            "{}",
            tr!(
                "{:>10}  共享 {:>10}  {:>8} 个文件  {}{}",
                "{:>10}  shared {:>10}  {:>8} files  {}{}",
                human_bytes(r.logical),
                human_bytes(r.shared),
                r.files,
                r.root.display(),
                if r.baseline {
                    pick("（热基线）", " (warm baseline)")
                } else {
                    ""
                }
            )
        );
    }
    println!(
        "{}",
        tr!(
            "合计 {}，其中 {} 为共享（按文件首个数据块估算）",
            "Total {}, of which {} is shared (estimated from the first block of each file)",
            human_bytes(logical),
            human_bytes(shared)
        )
    );
    Ok(0)
}
