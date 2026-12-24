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
use std::path::{Path, PathBuf};

const DEV_DRIVE_GUIDE: &str = r#"在 Windows 11 上创建 Dev Drive（ReFS，支持写时复制）：

1. 以管理员身份打开 PowerShell，按需修改路径、大小和盘符后执行：

   New-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -SizeBytes 100GB -Dynamic
   $disk = Mount-VHD -Path "$env:USERPROFILE\DevDrive.vhdx" -Passthru | Initialize-Disk -PartitionStyle GPT -Passthru
   $part = $disk | New-Partition -UseMaximumSize -DriveLetter V
   Format-Volume -DriveLetter V -DevDrive

   如果提示找不到 New-VHD，请改用“设置 > 系统 > 存储 > 高级存储设置 > 磁盘和卷 > 创建开发驱动器”。

2. 把仓库克隆或移动到新的盘符下。
3. 在仓库目录中重新运行 cowwt doctor，确认写时复制可用。"#;

const TAKEN_OVER: &str = "当前终端的 git 已由 cowwt 接管";

struct Line;

impl Line {
    fn ok(name: &str, text: impl std::fmt::Display) {
        println!("[正常] {name}: {text}");
    }
    fn bad(name: &str, text: impl std::fmt::Display) {
        println!("[注意] {name}: {text}");
    }
    fn info(name: &str, text: impl std::fmt::Display) {
        println!("[信息] {name}: {text}");
    }
}

pub fn run(args: &DoctorArgs) -> Result<i32> {
    if args.setup_devdrive {
        if cfg!(windows) {
            println!("{DEV_DRIVE_GUIDE}");
        } else {
            println!("Dev Drive 只适用于 Windows，当前系统不需要。");
        }
        return Ok(0);
    }

    let git = Git::discover(&[])?;
    let cwd = std::env::current_dir()?;
    Line::info("版本", env!("CARGO_PKG_VERSION"));
    Line::info("数据目录", home().display());
    if let Some(text) = super::npm::status() {
        Line::info("npm 副本", text);
    }
    let version = capture_text(git.at(&cwd).arg("--version")).unwrap_or_default();
    Line::ok("真实 git", format!("{}（{version}）", git.exe().display()));

    check_shim();
    check_git_hook(&git, &cwd);
    let claude = std::fs::read_to_string(claude_settings()).unwrap_or_default();
    if claude.contains("cowwt") && claude.contains("hook claude") {
        Line::info("Claude Code hook", "已登记");
    }
    check_storage(&cwd);
    match Repo::at(&git, &cwd) {
        Ok(repo) => check_repo(&repo)?,
        Err(_) => Line::info("仓库", "当前目录不在 git 仓库内"),
    }
    Ok(0)
}

fn check_shim() {
    let as_subcommand = std::env::args_os().next().is_some_and(|a| {
        Path::new(&a)
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("git-cow"))
    });
    if as_subcommand && cowwt_git_shim::launched_through_shim() {
        Line::ok("透明接管", TAKEN_OVER);
        return;
    }
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first: Option<PathBuf> = std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file());
    let shim = shims_dir().join(name);
    match first {
        Some(p) if p == shim => Line::ok("透明接管", TAKEN_OVER),
        Some(p) if shim.exists() => Line::bad(
            "透明接管",
            format!(
                "已安装，但当前终端优先使用 {}。请重新打开终端；若仍如此，检查启动文件是否在 cowwt 之后又修改了 PATH",
                p.display()
            ),
        ),
        _ => Line::bad("透明接管", "未安装，运行 cowwt setup 启用"),
    }
}

fn check_git_hook(git: &Git, cwd: &Path) {
    let key = format!("hook.{HOOK_NAME}.command");
    if succeeds(git.at(cwd).args(["config", "--get", &key])) {
        Line::ok("兜底 hook", "已登记");
    } else if supports_config_hooks(git, cwd) {
        Line::bad("兜底 hook", "未登记，运行 cowwt setup 启用");
    } else {
        Line::info(
            "兜底 hook",
            "当前 git 不支持配置式 hook（需要 2.54 或更高）",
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
        Line::ok("存储", format!("{name}，可用 {}", mechanism()));
        return;
    }
    let advice = if cfg!(windows) {
        "将正常检出并只带入小体积配置文件。运行 cowwt doctor --setup-devdrive 查看启用方法"
    } else if cfg!(target_os = "linux") {
        "将正常检出并只带入小体积配置文件。可设置 fallback = \"overlay\" 共享基线缓存"
    } else {
        "将正常检出并只带入小体积配置文件"
    };
    Line::bad("存储", format!("{name} 不支持写时复制，{advice}"));
}

fn check_repo(repo: &Repo) -> Result<()> {
    let cfg = Config::load(config_root(repo).as_deref());
    let mode = match (cfg.enabled, cfg.mode) {
        (false, _) => "已停用",
        (_, Mode::Strict) => "strict（只检出被跟踪的文件）",
        (_, Mode::Warm) => "warm（同时带入忽略的缓存）",
    };
    Line::info("仓库模式", mode);
    match Baseline::current(repo) {
        Some(b) => Line::info(
            "热基线",
            format!(
                "{}，缓存 {}",
                &b.commit[..b.commit.len().min(12)],
                b.caches.join("、")
            ),
        ),
        None => Line::info("热基线", "尚未建立"),
    }

    let trees: Vec<_> = repo.worktrees()?.into_iter().filter(|w| !w.bare).collect();
    if let Some((main, rest)) = trees.split_first() {
        for w in rest {
            let shares = Donor::from_worktree(main).is_some_and(|d| d.shares_storage_with(&w.root));
            if !shares {
                Line::bad(
                    "工作区",
                    format!(
                        "{} 与主工作区不在可共享的同一卷上",
                        canonical(&w.root).display()
                    ),
                );
            }
        }
        Line::info("工作区", format!("共 {} 个", trees.len()));
    }

    if cfg.fallback == Fallback::Overlay {
        if overlay::available() {
            Line::ok("fuse-overlayfs", "可用");
        } else {
            Line::bad("fuse-overlayfs", "不可用，请先安装该软件包");
        }
    }
    let lost = overlay::load(&repo.state_dir())
        .iter()
        .filter(|m| !m.is_mounted())
        .count();
    if lost > 0 {
        Line::bad(
            "缓存挂载",
            format!("{lost} 处未挂载，运行 cowwt overlay remount 恢复"),
        );
    }
    Ok(())
}
