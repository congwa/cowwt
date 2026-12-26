//! 执行用户的 `post-checkout` hook，保持与原生 `git worktree add` 相同的参数与环境。

use super::cmd::Git;
use crate::fs::Anchor;
use anyhow::Result;
use std::path::Path;

/// cowwt 在 git 配置中登记的 hook 名称。
pub const HOOK_NAME: &str = "cowwt";
/// 由 cowwt 自己触发 hook 时设置，避免兜底 hook 重复处理。
pub const SKIP_ENV: &str = "COWWT_SKIP_HOOK";

const EVENT: &str = "post-checkout";

/// 刚创建好的工作区。hook 只在这个目录里执行，它的路径换成别人的目录也不会跑错地方。
pub struct Site<'a> {
    pub dir: &'a Anchor,
    /// 该工作区私有的 git 目录。
    pub git_dir: &'a Path,
}

/// 返回 hook 的退出码；没有 hook 时为 0。
///
/// 执行第一个 hook 的前一刻询问 `ready`，它返回 `false` 时不执行，结果为 `None`。
pub fn run_post_checkout(
    git: &Git,
    site: &Site,
    commit: &str,
    ready: &dyn Fn() -> bool,
) -> Result<Option<i32>> {
    let null_oid = "0".repeat(commit.len());
    imp::run(git, site, &[&null_oid, commit, "1"], ready)
}

/// git 的 `git hook run` 会向 hook 泄漏 `GIT_DIR`，而原生 worktree add 不会，因此在 Unix 上自行执行。
#[cfg(unix)]
mod imp {
    use super::super::cmd::{self, capture_text, exit_code, Git};
    use super::{Site, EVENT, HOOK_NAME, SKIP_ENV};
    use anyhow::{Context, Result};
    use cowwt_git_shim::lang::pick;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    /// 指明 git 目录，不从路径重新发现仓库。
    fn ask(git: &Git, site: &Site) -> Command {
        git.detached(site.git_dir, site.dir.path(), &site.git_dir.join("index"))
    }

    pub fn run(
        git: &Git,
        site: &Site,
        args: &[&str],
        ready: &dyn Fn() -> bool,
    ) -> Result<Option<i32>> {
        let mut commands = Vec::new();
        for command in configured(git, site)? {
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg(format!("{command} \"$@\""))
                .arg(&command)
                .args(args);
            commands.push(cmd);
        }
        let path = capture_text(ask(git, site).args([
            "rev-parse",
            "--git-path",
            &format!("hooks/{EVENT}"),
        ]))?;
        let script = site.dir.path().join(path);
        let runnable = script
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if runnable {
            let mut cmd = Command::new(&script);
            cmd.args(args);
            commands.push(cmd);
        }
        if commands.is_empty() {
            return Ok(Some(0));
        }
        if !ready() {
            return Ok(None);
        }
        let mut code = 0;
        for cmd in commands {
            code = code.max(spawn(cmd, site)?);
        }
        Ok(Some(code))
    }

    fn spawn(mut cmd: Command, site: &Site) -> Result<i32> {
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            cmd.env_remove(name);
        }
        // 与 git 一致：hook 的 stdout 并入 stderr。
        let stderr = std::io::stderr();
        site.dir.enter(&mut cmd)?;
        let status = cmd
            .env(SKIP_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                std::os::fd::AsFd::as_fd(&stderr).try_clone_to_owned()?,
            ))
            .status();
        match status {
            Ok(s) => Ok(exit_code(s)),
            // 没有 shebang 的脚本：git 会交给 sh 执行。
            Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
                let mut sh = Command::new("sh");
                sh.arg(cmd.get_program()).args(cmd.get_args());
                spawn(sh, site)
            }
            Err(e) => Err(e).with_context(|| {
                pick(
                    "无法执行 post-checkout hook",
                    "cannot run the post-checkout hook",
                )
            }),
        }
    }

    /// 配置式 hook（`hook.<name>.event`）对应的命令，不含 cowwt 自己。
    fn configured(git: &Git, site: &Site) -> Result<Vec<String>> {
        // 没有匹配项时 git config 退出码为 1，属于正常情况。
        let out = cmd::run(ask(git, site).args(["config", "-z", "--get-regexp", r"^hook\."]))?;
        let out = String::from_utf8_lossy(&out.stdout);
        let mut names: Vec<String> = Vec::new();
        let mut commands = HashMap::new();
        let mut disabled = Vec::new();
        for item in out.split('\0').filter(|s| !s.is_empty()) {
            let (key, value) = item.split_once('\n').unwrap_or((item, ""));
            let Some((name, field)) = key
                .strip_prefix("hook.")
                .and_then(|rest| rest.rsplit_once('.'))
            else {
                continue;
            };
            match field {
                "event" if value == EVENT && name != HOOK_NAME => {
                    if !names.iter().any(|n| n == name) {
                        names.push(name.to_owned());
                    }
                }
                "command" => {
                    commands.insert(name.to_owned(), value.to_owned());
                }
                "enabled" if matches!(value, "false" | "no" | "off" | "0") => {
                    disabled.push(name.to_owned());
                }
                _ => {}
            }
        }
        names.retain(|n| !disabled.contains(n));
        if names.is_empty() || !supported(git, site) {
            return Ok(Vec::new());
        }
        Ok(names.iter().filter_map(|n| commands.remove(n)).collect())
    }

    /// 旧版 git 会忽略这些配置，此时我们也不能执行它们。
    fn supported(git: &Git, site: &Site) -> bool {
        cmd::succeeds(ask(git, site).args(["hook", "list", EVENT]))
    }
}

#[cfg(not(unix))]
mod imp {
    use super::super::cmd::{exit_code, Git};
    use super::{Site, EVENT, SKIP_ENV};
    use anyhow::Result;

    pub fn run(
        git: &Git,
        site: &Site,
        args: &[&str],
        ready: &dyn Fn() -> bool,
    ) -> Result<Option<i32>> {
        if !ready() {
            return Ok(None);
        }
        // 目录句柄打开期间别人无法移动它，路径始终有效。
        let mut cmd = git.at(site.dir.path());
        cmd.env_remove(cowwt_git_shim::BYPASS_ENV)
            .env(SKIP_ENV, "1")
            .args(["hook", "run", "--ignore-missing", EVENT, "--"])
            .args(args);
        Ok(Some(exit_code(cmd.status()?)))
    }
}

/// 当前 git 是否支持配置式 hook。
pub fn supports_config_hooks(git: &Git, dir: &Path) -> bool {
    // `git hook list` 与配置式 hook 同时引入；没有任何 hook 时退出码为 1，未知子命令为 129。
    super::cmd::run(git.at(dir).args(["hook", "list", EVENT]))
        .is_ok_and(|o| matches!(o.status.code(), Some(0 | 1)))
}
