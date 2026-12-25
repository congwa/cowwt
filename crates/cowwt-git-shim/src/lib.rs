//! 透明 `git` 拦截层。
//!
//! 每一次 `git` 调用都会经过这里，所以本 crate 不依赖任何第三方库，
//! 热路径上只做参数扫描和少量 `stat`，随后立刻把控制权交给真实的 git。

pub mod lang;

use lang::pick;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// 设为 `1` 时完全绕过 cowwt。
pub const BYPASS_ENV: &str = "COWWT_BYPASS";
/// 强制指定真实 git 的路径。
pub const REAL_GIT_ENV: &str = "COWWT_REAL_GIT";
/// 放在 shim 目录里的标记文件，查找真实 git 时跳过带标记的目录。
pub const SHIM_MARKER: &str = ".cowwt-shim";
/// 记录执行真实 git 的进程号。`exec` 不换进程号，再次进入时相同即说明绕回了自己。
const SHIM_PID_ENV: &str = "COWWT_SHIM_PID";
/// 以子进程方式转交给真实 git 时，记录发起转交的进程号。
const HANDOVER_ENV: &str = "COWWT_HANDOVER_PID";

#[cfg(windows)]
const GIT_NAMES: &[&str] = &["git.exe", "git.cmd"];
#[cfg(not(windows))]
const GIT_NAMES: &[&str] = &["git"];

#[cfg(windows)]
const WELL_KNOWN: &[&str] = &[
    r"C:\Program Files\Git\cmd\git.exe",
    r"C:\Program Files\Git\bin\git.exe",
    r"C:\Program Files (x86)\Git\cmd\git.exe",
];
#[cfg(not(windows))]
const WELL_KNOWN: &[&str] = &[
    "/usr/bin/git",
    "/opt/homebrew/bin/git",
    "/usr/local/bin/git",
    "/home/linuxbrew/.linuxbrew/bin/git",
];

/// 带独立取值的 git 全局选项（`--opt=value` 写法不在此列）。
const GLOBALS_WITH_VALUE: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
    "--attr-source",
];

/// 需要由 cowwt 处理的 worktree 子命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Add,
    Remove,
    Prune,
}

/// 一次被拦截的调用：全局选项、子命令、子命令之后的参数。
#[derive(Debug, PartialEq, Eq)]
pub struct Intercept<'a> {
    pub globals: &'a [OsString],
    pub verb: Verb,
    pub rest: &'a [OsString],
}

/// 判断这次 git 调用是否为 `worktree add/remove/prune`。`args` 不含 argv[0]。
pub fn classify(args: &[OsString]) -> Option<Intercept<'_>> {
    let sub = subcommand_index(args)?;
    if args[sub] != "worktree" {
        return None;
    }
    let verb = match args.get(sub + 1)?.to_str()? {
        "add" => Verb::Add,
        "remove" => Verb::Remove,
        "prune" => Verb::Prune,
        _ => return None,
    };
    Some(Intercept {
        globals: &args[..sub],
        verb,
        rest: &args[sub + 2..],
    })
}

/// 跳过全局选项，返回子命令所在下标。
fn subcommand_index(args: &[OsString]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_encoded_bytes();
        if !arg.starts_with(b"-") {
            return Some(i);
        }
        let takes_value = GLOBALS_WITH_VALUE.iter().any(|o| o.as_bytes() == arg);
        i += if takes_value { 2 } else { 1 };
    }
    None
}

/// argv[0] 是否表示“以 git 的身份被调用”。
pub fn invoked_as_git(argv0: &OsStr) -> bool {
    Path::new(argv0)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("git"))
}

/// 是否要求绕过 cowwt。
pub fn bypassed() -> bool {
    std::env::var_os(BYPASS_ENV).is_some_and(|v| !v.is_empty() && v != "0") || handed_over()
}

/// 转交出去的 git 其实是包装脚本，又 `exec` 回了 cowwt。`exec` 不换父进程，据此识别。
#[cfg(unix)]
fn handed_over() -> bool {
    std::env::var(HANDOVER_ENV).is_ok_and(|v| v == std::os::unix::process::parent_id().to_string())
}

#[cfg(not(unix))]
fn handed_over() -> bool {
    false
}

/// 本进程是否由经过 shim 的 git 启动（如 `git cow …`）。
///
/// git 会把自己的 exec-path 插到子进程 PATH 最前面，这时看 PATH 判断不出是否已接管。
pub fn launched_through_shim() -> bool {
    std::env::var_os(SHIM_PID_ENV).is_some()
}

/// 定位真实的 git：跳过 cowwt 自己的 shim。
pub fn find_real_git() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(REAL_GIT_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok());
    let usable = |p: &Path| {
        p.is_file()
            && !p.parent().is_some_and(|d| d.join(SHIM_MARKER).exists())
            && (me.is_none() || p.canonicalize().ok() != me)
    };
    // 版本管理器一类的包装脚本可能又把我们 exec 回来，此时不再信任 PATH。
    let looped = std::env::var(SHIM_PID_ENV).is_ok_and(|v| v == std::process::id().to_string());
    if !looped {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path).filter(|d| !d.as_os_str().is_empty()) {
            if let Some(hit) = GIT_NAMES.iter().map(|n| dir.join(n)).find(|p| usable(p)) {
                return Some(hit);
            }
        }
    }
    WELL_KNOWN.iter().map(PathBuf::from).find(|p| usable(p))
}

fn program(cmd: &Command) -> String {
    cmd.get_program().to_string_lossy().into_owned()
}

fn real_git(args: &[OsString]) -> Option<Command> {
    let mut cmd = Command::new(find_real_git()?);
    cmd.args(args)
        .env(SHIM_PID_ENV, std::process::id().to_string());
    Some(cmd)
}

/// 需要在 git 运行期间继续持有锁时，用子进程代替 [`exec_real_git`]。
pub fn handover_command(args: &[OsString]) -> Option<Command> {
    let mut cmd = real_git(args)?;
    cmd.env(HANDOVER_ENV, std::process::id().to_string());
    Some(cmd)
}

/// 把当前进程替换成真实的 git；Windows 没有 exec，改为等待子进程并透传退出码。
pub fn exec_real_git(args: &[OsString]) -> ! {
    let Some(mut cmd) = real_git(args) else {
        eprintln!(
            "{}",
            pick(
                "cowwt: 在 PATH 中找不到真实的 git，请先安装 git",
                "cowwt: cannot find the real git in PATH. Install git first"
            )
        );
        std::process::exit(127);
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!(
            "{}",
            tr!(
                "cowwt: 无法执行 {}: {err}",
                "cowwt: cannot run {}: {err}",
                program(&cmd)
            )
        );
        std::process::exit(126);
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(err) => {
            eprintln!(
                "{}",
                tr!(
                    "cowwt: 无法执行 {}: {err}",
                    "cowwt: cannot run {}: {err}",
                    program(&cmd)
                )
            );
            std::process::exit(126);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<OsString> {
        s.iter().map(OsString::from).collect()
    }

    #[test]
    fn finds_worktree_after_global_options() {
        let args = v(&[
            "-C",
            "worktree",
            "-c",
            "a.b=c",
            "--no-pager",
            "worktree",
            "add",
            "../x",
        ]);
        let hit = classify(&args).unwrap();
        assert_eq!(hit.verb, Verb::Add);
        assert_eq!(hit.globals.len(), 5);
        assert_eq!(hit.rest, &v(&["../x"])[..]);
    }

    #[test]
    fn ignores_everything_else() {
        for args in [
            &["status"][..],
            &["worktree"],
            &["worktree", "list"],
            &["commit", "-m", "worktree", "add"],
            &["--git-dir", "worktree", "add"],
            &["--version"],
            &["-C"],
            &[],
        ] {
            assert_eq!(classify(&v(args)), None, "{args:?}");
        }
    }

    #[test]
    fn recognises_git_argv0() {
        assert!(invoked_as_git(OsStr::new("git")));
        assert!(invoked_as_git(OsStr::new("/a/b/git")));
        assert!(!invoked_as_git(OsStr::new("/a/b/git-cow")));
        assert!(!invoked_as_git(OsStr::new("cowwt")));
    }
}
