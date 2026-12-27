//! 环境体检。

use super::setup::{claude_settings, shims_dir};
use crate::cli::DoctorArgs;
use anyhow::Result;
use cowwt_core::config::{home, Config, Fallback, Mode};
use cowwt_core::fs::{can_clone, canonical, filesystem_name, mechanism, overlay, unique_sibling};
use cowwt_core::git::baseline::Baseline;
use cowwt_core::git::cmd::{capture_text, succeeds};
use cowwt_core::git::donor::Donor;
use cowwt_core::git::hooks::{supports_config_hooks, HOOK_NAME};
use cowwt_core::git::{Git, Repo};
use cowwt_core::ops::add::config_root;
use cowwt_core::ops::recover;
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::path::{Path, PathBuf};

const DEV_DRIVE_GUIDE_ZH: &str = r#"在 Windows 11 上创建 Dev Drive（ReFS，支持写时复制）：

1. 以管理员身份打开 PowerShell，按需修改路径、大小和盘符后执行：

   New-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -SizeBytes 100GB -Dynamic
   $disk = Mount-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -Passthru | Initialize-Disk -PartitionStyle GPT -Passthru
   $part = $disk | New-Partition -UseMaximumSize -DriveLetter V
   Format-Volume -DriveLetter V -DevDrive

   如果提示找不到 New-VHD，请改用“设置 > 系统 > 存储 > 高级存储设置 > 磁盘和卷 > 创建开发驱动器”。

2. 把仓库克隆或移动到新的盘符下。
3. 在仓库目录中重新运行 cowwt doctor，确认写时复制可用。"#;

const DEV_DRIVE_GUIDE_EN: &str = r#"Create a Dev Drive on Windows 11 (ReFS, supports copy-on-write):

1. Open PowerShell as administrator. Change the path, size and drive letter as needed, then run:

   New-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -SizeBytes 100GB -Dynamic
   $disk = Mount-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -Passthru | Initialize-Disk -PartitionStyle GPT -Passthru
   $part = $disk | New-Partition -UseMaximumSize -DriveLetter V
   Format-Volume -DriveLetter V -DevDrive

   If New-VHD is not found, use Settings > System > Storage > Advanced storage settings > Disks & volumes > Create dev drive instead.

2. Clone or move your repository to the new drive.
3. Run cowwt doctor again in the repository to confirm that copy-on-write is available."#;

fn taken_over() -> &'static str {
    pick(
        "当前终端的 git 已由 cowwt 接管",
        "git in this terminal is handled by cowwt",
    )
}

struct Line;

impl Line {
    fn ok(name: &str, text: impl std::fmt::Display) {
        println!("{}", tr!("[正常] {name}: {text}", "[ok]   {name}: {text}"));
    }
    fn bad(name: &str, text: impl std::fmt::Display) {
        println!("{}", tr!("[注意] {name}: {text}", "[warn] {name}: {text}"));
    }
    fn info(name: &str, text: impl std::fmt::Display) {
        println!("{}", tr!("[信息] {name}: {text}", "[info] {name}: {text}"));
    }
}

pub fn run(args: &DoctorArgs) -> Result<i32> {
    if args.setup_devdrive {
        if cfg!(windows) {
            println!("{}", pick(DEV_DRIVE_GUIDE_ZH, DEV_DRIVE_GUIDE_EN));
        } else {
            println!(
                "{}",
                pick(
                    "Dev Drive 只适用于 Windows，当前系统不需要。",
                    "Dev Drive is for Windows only. This system does not need it."
                )
            );
        }
        return Ok(0);
    }

    let git = Git::discover(&[])?;
    let cwd = std::env::current_dir()?;
    if args.verify_content {
        return verify_content(&Repo::at(&git, &cwd)?);
    }
    Line::info(pick("版本", "Version"), env!("CARGO_PKG_VERSION"));
    Line::info(pick("数据目录", "Data directory"), home().display());
    if let Some(text) = super::npm::status() {
        Line::info(pick("npm 副本", "npm copy"), text);
    }
    let version = capture_text(git.at(&cwd).arg("--version")).unwrap_or_default();
    Line::ok(
        pick("真实 git", "Real git"),
        tr!("{}（{version}）", "{} ({version})", git.exe().display()),
    );

    check_shim();
    check_git_hook(&git, &cwd);
    let claude = std::fs::read_to_string(claude_settings()).unwrap_or_default();
    if claude.contains("cowwt") && claude.contains("hook claude") {
        Line::info("Claude Code hook", pick("已登记", "registered"));
    }
    check_storage(&cwd);
    match Repo::at(&git, &cwd) {
        Ok(repo) => check_repo(&repo)?,
        Err(_) => Line::info(
            pick("仓库", "Repository"),
            pick(
                "当前目录不在 git 仓库内",
                "the current directory is not inside a git repository",
            ),
        ),
    }
    Ok(0)
}

/// 只读检查，发现问题时退出码为 1。
fn verify_content(repo: &Repo) -> Result<i32> {
    let mut found = false;
    for tree in repo.worktrees()?.iter().filter(|w| !w.bare) {
        let name = tree.root.display().to_string();
        let list = recover::silently_changed(repo, tree)?;
        if list.is_empty() {
            Line::ok(&name, pick("没有发现问题", "no problems found"));
            continue;
        }
        found = true;
        Line::bad(
            &name,
            tr!(
                "{} 个文件的内容与 git 的记录不同，但 git status 不会显示。确认不需要其中的改动后，可删除这些文件再运行 git checkout -- <文件>",
                "{} files differ from what git recorded, but git status does not show them. If you do not need the changes, delete the files and run git checkout -- <file>",
                list.len()
            ),
        );
        for path in list {
            println!("    {}", path.display());
        }
    }
    Ok(i32::from(found))
}

/// 被强制终止的操作与保留的文件。
fn check_leftovers(repo: &Repo) {
    let name = pick("未完成的操作", "Unfinished operations");
    let pending = recover::abandoned(repo);
    if pending > 0 {
        for note in recover::recover_abandoned(repo) {
            Line::bad(name, note);
        }
        let left = recover::abandoned(repo);
        Line::info(
            name,
            tr!(
                "发现 {pending} 个，已收尾 {} 个",
                "{pending} found, {} finished",
                pending - left.min(pending)
            ),
        );
    }
    let name = pick("保留的文件", "Kept files");
    let kept = recover::list(repo).unwrap_or_else(|e| {
        Line::bad(name, format!("{e:#}"));
        Vec::new()
    });
    if !kept.is_empty() {
        Line::bad(
            name,
            tr!(
                "{} 组，运行 cowwt recover list 查看",
                "{} groups. Run cowwt recover list to see them",
                kept.len()
            ),
        );
    }
    Line::info(
        pick("去重方式", "Compact method"),
        cowwt_core::share::protocol(),
    );
}

fn check_shim() {
    let as_subcommand = std::env::args_os().next().is_some_and(|a| {
        Path::new(&a)
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("git-cow"))
    });
    if as_subcommand && cowwt_git_shim::launched_through_shim() {
        Line::ok(pick("透明接管", "Takeover"), taken_over());
        return;
    }
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first: Option<PathBuf> = std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file());
    let shim = shims_dir().join(name);
    match first {
        Some(p) if p == shim => Line::ok(pick("透明接管", "Takeover"), taken_over()),
        Some(p) if shim.exists() => Line::bad(
            pick("透明接管", "Takeover"),
            tr!("已安装，但当前终端优先使用 {}。请重新打开终端；若仍如此，检查启动文件是否在 cowwt 之后又修改了 PATH", "installed, but this terminal finds {} first. Open a new terminal. If that does not help, check whether a startup file changes PATH after cowwt",
                p.display()
            ),
        ),
        _ => Line::bad(pick("透明接管", "Takeover"), pick("未安装，运行 cowwt setup 启用", "not installed. Run cowwt setup to enable it")),
    }
}

fn check_git_hook(git: &Git, cwd: &Path) {
    let key = format!("hook.{HOOK_NAME}.command");
    if succeeds(git.at(cwd).args(["config", "--get", &key])) {
        Line::ok(
            pick("兜底 hook", "Fallback hook"),
            pick("已登记", "registered"),
        );
    } else if supports_config_hooks(git, cwd) {
        Line::bad(
            pick("兜底 hook", "Fallback hook"),
            pick(
                "未登记，运行 cowwt setup 启用",
                "not registered. Run cowwt setup to enable it",
            ),
        );
    } else {
        Line::info(
            pick("兜底 hook", "Fallback hook"),
            pick(
                "当前 git 不支持配置式 hook（需要 2.54 或更高）",
                "this git does not support config-based hooks (2.54 or later required)",
            ),
        );
    }
}

/// 用一个临时文件实测当前目录能否写时复制。
fn check_storage(dir: &Path) {
    let name = filesystem_name(dir);
    let sample = unique_sibling(&dir.join("sample"));
    let works = std::fs::write(&sample, vec![b'x'; 64 * 1024]).is_ok() && can_clone(&sample, dir);
    let _ = std::fs::remove_file(&sample);
    if works {
        Line::ok(
            pick("存储", "Storage"),
            tr!("{name}，可用 {}", "{name}, {} available", mechanism()),
        );
        return;
    }
    let advice = if cfg!(windows) {
        pick("将正常检出并只带入小体积配置文件。运行 cowwt doctor --setup-devdrive 查看启用方法", "worktrees use a normal checkout plus small config files. Run cowwt doctor --setup-devdrive to see how to enable it")
    } else if cfg!(target_os = "linux") {
        pick("将正常检出并只带入小体积配置文件。可设置 fallback = \"overlay\" 共享基线缓存", "worktrees use a normal checkout plus small config files. Set fallback = \"overlay\" to share the baseline caches")
    } else {
        pick(
            "将正常检出并只带入小体积配置文件",
            "worktrees use a normal checkout plus small config files",
        )
    };
    Line::bad(
        pick("存储", "Storage"),
        tr!(
            "{name} 不支持写时复制，{advice}",
            "{name} does not support copy-on-write; {advice}"
        ),
    );
}

fn check_repo(repo: &Repo) -> Result<()> {
    let cfg = Config::load(config_root(repo).as_deref());
    let mode = match (cfg.enabled, cfg.mode) {
        (false, _) => pick("已停用", "disabled"),
        (_, Mode::Strict) => pick(
            "strict（只检出被跟踪的文件）",
            "strict (tracked files only)",
        ),
        (_, Mode::Warm) => pick(
            "warm（同时带入忽略的缓存）",
            "warm (brings ignored caches along)",
        ),
    };
    Line::info(pick("仓库模式", "Repository mode"), mode);
    check_leftovers(repo);
    match Baseline::current(repo) {
        Some(b) => Line::info(
            pick("热基线", "Warm baseline"),
            tr!(
                "{}，缓存 {}",
                "{}, caches: {}",
                &b.commit[..b.commit.len().min(12)],
                b.caches.join(pick("、", ", "))
            ),
        ),
        None => Line::info(
            pick("热基线", "Warm baseline"),
            pick("尚未建立", "not created yet"),
        ),
    }

    let trees: Vec<_> = repo.worktrees()?.into_iter().filter(|w| !w.bare).collect();
    if let Some((main, rest)) = trees.split_first() {
        for w in rest {
            let shares = Donor::from_worktree(main).is_some_and(|d| d.shares_storage_with(&w.root));
            if !shares {
                Line::bad(
                    pick("工作区", "Worktrees"),
                    tr!(
                        "{} 与主工作区不在可共享的同一卷上",
                        "{} is not on the same shareable volume as the main worktree",
                        canonical(&w.root).display()
                    ),
                );
            }
        }
        Line::info(
            pick("工作区", "Worktrees"),
            tr!("共 {} 个", "{} in total", trees.len()),
        );
    }

    if cfg.fallback == Fallback::Overlay {
        if overlay::available() {
            Line::ok("fuse-overlayfs", pick("可用", "available"));
        } else {
            Line::bad(
                "fuse-overlayfs",
                pick(
                    "不可用，请先安装该软件包",
                    "not available. Install the package first",
                ),
            );
        }
    }
    let lost = overlay::load(&repo.state_dir())
        .iter()
        .filter(|m| !m.is_mounted())
        .count();
    if lost > 0 {
        Line::bad(
            pick("缓存挂载", "Cache mounts"),
            tr!(
                "{lost} 处未挂载，运行 cowwt overlay remount 恢复",
                "{lost} not mounted. Run cowwt overlay remount to restore"
            ),
        );
    }
    Ok(())
}
