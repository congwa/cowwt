//! 参数定义与分发。

use crate::cmd;
use clap::{Args, Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;

/// 解决 git worktree 越开越占磁盘的问题：用写时复制让工作区共享相同的数据。
#[derive(Parser)]
#[command(name = "cowwt", version, about, disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 安装并启用全局透明接管（可重复执行）
    Setup(SetupArgs),
    /// 撤销 setup 的全部改动
    Uninstall,
    /// 创建 worktree，参数与 `git worktree add` 相同；可省略路径
    Add(AddArgs),
    /// 删除 worktree，参数与 `git worktree remove` 相同
    Remove(RemoveArgs),
    /// 清理失效的 worktree 记录与缓存挂载，参数与 `git worktree prune` 相同
    Prune(RawArgs),
    /// 让已有的 worktree 与主工作区共享相同内容，释放重复占用的空间
    Compact(CompactArgs),
    /// 管理热基线
    Baseline {
        #[command(subcommand)]
        action: BaselineAction,
    },
    /// 管理 Linux 上的叠加缓存挂载
    Overlay {
        #[command(subcommand)]
        action: OverlayAction,
    },
    /// 显示各 worktree 的占用与共享情况
    Stats,
    /// 检查环境与接管状态
    Doctor(DoctorArgs),
    /// 供其他工具调用的 hook 入口
    Hook {
        #[command(subcommand)]
        kind: HookKind,
    },
}

#[derive(Args)]
pub struct SetupArgs {
    /// 不接管 git，只启用 `git cow` 子命令
    #[arg(long)]
    pub no_shim: bool,
    /// 不登记 git 的 post-checkout 兜底 hook
    #[arg(long)]
    pub no_git_hook: bool,
    /// 额外把 Claude Code 的 worktree 创建交给 cowwt 的 hook
    #[arg(long)]
    pub claude_hook: bool,
    /// 在指定仓库写入 .cursor/worktrees.json
    #[arg(long, value_name = "仓库")]
    pub cursor: Option<PathBuf>,
    /// Windows：同时调整系统级 PATH（需要管理员确认）
    #[arg(long)]
    pub system_path: bool,
    /// 只显示将要做的改动
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
struct AddArgs {
    /// 只检出被跟踪的文件
    #[arg(long, conflicts_with = "warm")]
    strict: bool,
    /// 同时带入忽略的缓存
    #[arg(long)]
    warm: bool,
    #[command(flatten)]
    raw: RawArgs,
}

#[derive(Args)]
struct RemoveArgs {
    /// 删除前把缓存移交给热基线
    #[arg(long, conflicts_with = "no_warm")]
    warm: bool,
    /// 不更新热基线
    #[arg(long)]
    no_warm: bool,
    #[command(flatten)]
    raw: RawArgs,
}

#[derive(Args)]
struct RawArgs {
    /// 传给 git 的参数
    #[arg(
        value_name = "GIT 参数",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    args: Vec<OsString>,
}

#[derive(Args)]
pub struct CompactArgs {
    /// 处理仓库的全部 worktree
    #[arg(long)]
    pub all: bool,
    /// 只处理被跟踪的文件，跳过依赖与构建缓存
    #[arg(long)]
    pub tracked_only: bool,
    /// 要处理的 worktree，默认当前目录
    pub path: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum BaselineAction {
    /// 用最新的默认分支和现有缓存重建基线
    Refresh {
        /// 指定缓存来源
        #[arg(long, value_name = "WORKTREE")]
        from: Option<PathBuf>,
        /// 先从远端获取最新提交
        #[arg(long)]
        fetch: bool,
    },
    /// 显示当前基线
    Status,
    /// 删除基线
    Clear,
}

#[derive(Subcommand)]
pub enum OverlayAction {
    /// 列出已登记的挂载
    List,
    /// 重新挂载（例如重启之后）
    Remount,
}

#[derive(Args)]
pub struct DoctorArgs {
    /// Windows：输出创建 Dev Drive 的步骤
    #[arg(long)]
    pub setup_devdrive: bool,
}

#[derive(Subcommand)]
enum HookKind {
    /// Claude Code 的 WorktreeCreate / WorktreeRemove
    Claude,
    /// Cursor 的 worktree 初始化脚本
    Cursor,
    /// git 的 post-checkout
    PostCheckout {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

pub fn run() -> i32 {
    let command = Cli::parse().command;
    let untouched = match &command {
        Command::Setup(a) => a.dry_run,
        Command::Uninstall => true,
        _ => false,
    };
    if !untouched {
        cmd::npm::refresh();
    }
    let result = match command {
        Command::Setup(a) => cmd::setup::install(&a),
        Command::Uninstall => cmd::setup::uninstall(),
        Command::Add(a) => {
            use cowwt_core::config::Mode;
            let mode = match (a.strict, a.warm) {
                (true, _) => Some(Mode::Strict),
                (_, true) => Some(Mode::Warm),
                _ => None,
            };
            cmd::worktree::add(&a.raw.args, mode)
        }
        Command::Remove(a) => {
            let warm = (a.warm || a.no_warm).then_some(a.warm);
            cmd::worktree::remove(&a.raw.args, warm)
        }
        Command::Prune(a) => cmd::worktree::prune(&a.args),
        Command::Compact(a) => cmd::worktree::compact(&a),
        Command::Baseline { action } => cmd::worktree::baseline(action),
        Command::Overlay { action } => cmd::worktree::overlay(&action),
        Command::Stats => cmd::worktree::stats(),
        Command::Doctor(a) => cmd::doctor::run(&a),
        Command::Hook { kind } => match kind {
            HookKind::Claude => cmd::hook::claude(),
            HookKind::Cursor => cmd::hook::cursor(),
            HookKind::PostCheckout { args } => cmd::hook::post_checkout(&args),
        },
    };
    result.unwrap_or_else(|e| {
        eprintln!("cowwt: {e:#}");
        1
    })
}
