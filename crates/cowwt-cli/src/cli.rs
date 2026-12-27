//! 参数定义与分发。

use crate::cmd;
use clap::{Args, Parser, Subcommand};
use cowwt_git_shim::lang::pick;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "cowwt", version, about = pick("解决 git worktree 越开越占磁盘的问题：用写时复制让工作区共享相同的数据", "Stop git worktrees from eating your disk: worktrees share the same data through copy-on-write"), disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = pick("安装并启用全局透明接管（可重复执行）", "Install cowwt and let it handle git worktree everywhere (safe to repeat)"))]
    Setup(SetupArgs),
    #[command(about = pick("撤销 setup 的全部改动", "Undo everything setup changed"))]
    Uninstall,
    #[command(about = pick("创建 worktree，参数与 `git worktree add` 相同；可省略路径", "Create a worktree. Same arguments as `git worktree add`; the path is optional"))]
    Add(AddArgs),
    #[command(about = pick("删除 worktree，参数与 `git worktree remove` 相同", "Remove a worktree. Same arguments as `git worktree remove`"))]
    Remove(RemoveArgs),
    #[command(about = pick("清理失效的 worktree 记录与缓存挂载，参数与 `git worktree prune` 相同", "Clean up stale worktree records and cache mounts. Same arguments as `git worktree prune`"))]
    Prune(RawArgs),
    #[command(about = pick("让已有的 worktree 与主工作区共享相同内容，释放重复占用的空间", "Make existing worktrees share identical content with the main worktree to free up space"))]
    Compact(CompactArgs),
    #[command(about = pick("查看或取回 cowwt 无法判断归属而保留的文件", "View or take back files that cowwt kept because it could not tell whose they were"))]
    Recover {
        #[command(subcommand)]
        action: RecoverAction,
    },
    #[command(about = pick("管理热基线", "Manage the warm baseline"))]
    Baseline {
        #[command(subcommand)]
        action: BaselineAction,
    },
    #[command(about = pick("管理 Linux 上的叠加缓存挂载", "Manage overlay cache mounts on Linux"))]
    Overlay {
        #[command(subcommand)]
        action: OverlayAction,
    },
    #[command(about = pick("显示各 worktree 的占用与共享情况", "Show the size of each worktree and how much of it is shared"))]
    Stats,
    #[command(about = pick("检查环境与接管状态", "Check the environment and whether cowwt is active"))]
    Doctor(DoctorArgs),
    #[command(about = pick("供其他工具调用的 hook 入口", "Hook entry points for other tools"))]
    Hook {
        #[command(subcommand)]
        kind: HookKind,
    },
}

#[derive(Args)]
pub struct SetupArgs {
    #[arg(help = pick("不接管 git，只启用 `git cow` 子命令", "Do not take over git; only enable the `git cow` subcommand"), long)]
    pub no_shim: bool,
    #[arg(help = pick("不登记 git 的 post-checkout 兜底 hook", "Do not register the post-checkout fallback hook"), long)]
    pub no_git_hook: bool,
    #[arg(help = pick("额外把 Claude Code 的 worktree 创建交给 cowwt 的 hook", "Also let cowwt's hook handle worktree creation in Claude Code"), long)]
    pub claude_hook: bool,
    #[arg(help = pick("在指定仓库写入 .cursor/worktrees.json", "Write .cursor/worktrees.json in this repository"), long, value_name = pick("仓库", "REPO"))]
    pub cursor: Option<PathBuf>,
    #[arg(help = pick("Windows：同时调整系统级 PATH（需要管理员确认）", "Windows: also change the system PATH (asks for administrator approval)"), long)]
    pub system_path: bool,
    #[arg(help = pick("只显示将要做的改动", "Only show what would change"), long)]
    pub dry_run: bool,
}

#[derive(Args)]
struct AddArgs {
    #[arg(help = pick("只检出被跟踪的文件", "Check out tracked files only"), long, conflicts_with = "warm")]
    strict: bool,
    #[arg(help = pick("同时带入忽略的缓存", "Bring ignored caches along"), long)]
    warm: bool,
    #[arg(help = pick("克隆后再核对一次全部文件的内容", "Check the content of every file again after cloning"), long)]
    verify: bool,
    #[command(flatten)]
    raw: RawArgs,
}

#[derive(Args)]
struct RemoveArgs {
    #[arg(help = pick("删除前把缓存移交给热基线；缓存比现有的少、旧或与锁文件不一致时报错并保留工作区", "Hand the caches over to the warm baseline before removing. Fails and keeps the worktree if they are fewer, older or do not match the lock files"), long, conflicts_with = "no_warm")]
    warm: bool,
    #[arg(help = pick("不更新热基线", "Do not update the warm baseline"), long)]
    no_warm: bool,
    #[command(flatten)]
    raw: RawArgs,
}

#[derive(Args)]
struct RawArgs {
    #[arg(help = pick("传给 git 的参数", "Arguments passed to git"), value_name = pick("GIT 参数", "GIT_ARGS"),
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    args: Vec<OsString>,
}

#[derive(Args)]
pub struct CompactArgs {
    #[arg(help = pick("处理仓库的全部 worktree", "Process every worktree of the repository"), long)]
    pub all: bool,
    #[arg(help = pick("只处理被跟踪的文件，跳过依赖与构建缓存", "Process tracked files only; skip dependencies and build caches"), long)]
    pub tracked_only: bool,
    #[arg(help = pick("使用普通优先级，更快但会占用更多处理器", "Run at normal priority: faster, but takes more CPU from other programs"), long)]
    pub fast: bool,
    #[arg(help = pick("只显示将处理的文件数量与大小", "Only show how many files would be processed and their size"), long)]
    pub dry_run: bool,
    #[arg(help = pick("要处理的 worktree，默认当前目录", "Worktree to process; defaults to the current directory"))]
    pub path: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum BaselineAction {
    #[command(about = pick("让热基线跟上默认分支，并换上更新的缓存；不会丢掉仍然有效的缓存", "Bring the baseline up to the default branch and to newer caches, without losing caches that are still valid"))]
    Refresh {
        #[arg(help = pick("以这个工作区为准，即使会减少或换成更旧的缓存", "Rebuild from this worktree, even if that means fewer or older caches"), long, value_name = "WORKTREE")]
        from: Option<PathBuf>,
        #[arg(help = pick("先从远端获取最新提交", "Fetch the latest commits from the remote first"), long)]
        fetch: bool,
    },
    #[command(about = pick("显示当前的热基线，以及各个工作区没有选用的原因", "Show the current baseline and why each worktree would not be used"))]
    Status,
    #[command(about = pick("删除热基线", "Delete the baseline"))]
    Clear,
}

#[derive(Subcommand)]
pub enum RecoverAction {
    #[command(about = pick("列出保留的文件", "List the kept files"))]
    List,
    #[command(about = pick("放回原位置；原位置已有文件时放在它旁边，不覆盖", "Put the files back. If a file exists there now, the kept one is placed next to it"))]
    Restore {
        #[arg(help = pick("recover list 显示的编号", "The ID shown by recover list"))]
        id: String,
    },
    #[command(about = pick("永久删除", "Delete permanently"))]
    Drop {
        #[arg(help = pick("recover list 显示的编号", "The ID shown by recover list"))]
        id: String,
        #[arg(help = pick("不询问，直接删除", "Delete without asking"), long, short)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum OverlayAction {
    #[command(about = pick("列出已登记的挂载", "List registered mounts"))]
    List,
    #[command(about = pick("重新挂载（例如重启之后）", "Mount again, for example after a restart"))]
    Remount,
}

#[derive(Args)]
pub struct DoctorArgs {
    #[arg(help = pick("Windows：输出创建 Dev Drive 的步骤", "Windows: print the steps to create a Dev Drive"), long)]
    pub setup_devdrive: bool,
    #[arg(help = pick("读取全部工作区，列出 git 认为没有改动、内容却不同的文件（只读）", "Read every worktree and list files that git considers unchanged although their content differs (read-only)"), long)]
    pub verify_content: bool,
}

#[derive(Subcommand)]
enum HookKind {
    #[command(about = pick("Claude Code 的 WorktreeCreate / WorktreeRemove", "WorktreeCreate / WorktreeRemove for Claude Code"))]
    Claude,
    #[command(about = pick("Cursor 的 worktree 初始化脚本", "Cursor worktree setup script"))]
    Cursor,
    #[command(about = pick("git 的 post-checkout", "git post-checkout"))]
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
            use cowwt_core::config::{Mode, Verify};
            let overrides = cowwt_core::ops::add::Overrides {
                mode: match (a.strict, a.warm) {
                    (true, _) => Some(Mode::Strict),
                    (_, true) => Some(Mode::Warm),
                    _ => None,
                },
                verify: a.verify.then_some(Verify::Content),
            };
            cmd::worktree::add(&a.raw.args, overrides)
        }
        Command::Remove(a) => {
            let warm = (a.warm || a.no_warm).then_some(a.warm);
            cmd::worktree::remove(&a.raw.args, warm)
        }
        Command::Prune(a) => cmd::worktree::prune(&a.args),
        Command::Compact(a) => cmd::worktree::compact(&a),
        Command::Recover { action } => cmd::recover::run(&action),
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
