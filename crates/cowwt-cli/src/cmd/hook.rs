//! 各类工具的 hook 协议适配。

use anyhow::{bail, ensure, Context, Result};
use cowwt_core::config::user_home;
use cowwt_core::fs::canonical;
use cowwt_core::git::cmd::succeeds;
use cowwt_core::git::hooks::SKIP_ENV;
use cowwt_core::git::repo::resolve_git_dir;
use cowwt_core::git::{Git, Repo};
use cowwt_core::ops::add::{config_root, Outcome, Overrides};
use cowwt_core::ops::{add, fill, remove};
use cowwt_core::{origin, ui};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// 与 Claude Code 自身行为一致：超过一天没有 fetch 才更新，且最多等待五秒。
const FETCH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const CLAUDE_DIR: &str = ".claude";
/// Cursor 用它告诉初始化命令，新工作区是从哪个目录创建的。
const CURSOR_ROOT_ENV: &str = "ROOT_WORKTREE_PATH";

/// git 的 post-checkout：只处理刚由原生 git 创建出来的 worktree。永远不影响 git 的退出码。
pub fn post_checkout(args: &[OsString]) -> Result<i32> {
    let text: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    let fresh = matches!(text.as_slice(), [prev, _, flag]
        if flag == "1" && !prev.is_empty() && prev.bytes().all(|b| b == b'0'));
    if !fresh || std::env::var_os(SKIP_ENV).is_some() || cowwt_git_shim::bypassed() {
        return Ok(0);
    }
    fill_here(None);
    Ok(0)
}

/// Cursor 在新 worktree 里执行初始化命令，此时源码已经就位，只需补齐缓存。
pub fn cursor() -> Result<i32> {
    fill_here(std::env::var_os(CURSOR_ROOT_ENV).map(PathBuf::from));
    Ok(0)
}

/// `from` 是已知的来源工作区；没有时从父进程推断。
fn fill_here(from: Option<PathBuf>) {
    let result = (|| {
        let git = Git::discover(&[])?;
        let here = std::env::current_dir()?;
        let from = from.or_else(|| origin::outside(&canonical(&here)));
        fill::run(&git, &here, from.as_deref())
    })();
    match result {
        Ok(report) if !report.is_empty() => ui::note(&report.summary()),
        Ok(_) => {}
        // 缓存只是锦上添花，带不进去不打扰用户。
        Err(e) => ui::detail(&tr!(
            "未能带入缓存: {e:#}",
            "could not bring caches along: {e:#}"
        )),
    }
}

/// Claude Code 的 `WorktreeCreate` / `WorktreeRemove`：从 stdin 读取 JSON。
pub fn claude() -> Result<i32> {
    let input: Value = serde_json::from_reader(std::io::stdin().lock()).with_context(|| {
        pick(
            "hook 输入不是有效的 JSON",
            "the hook input is not valid JSON",
        )
    })?;
    let field = |name: &str| {
        input
            .get(name)
            .and_then(Value::as_str)
            .with_context(|| tr!("hook 输入缺少 {name}", "the hook input is missing {name}"))
    };
    match field("hook_event_name")? {
        "WorktreeCreate" => {
            let path = claude_create(Path::new(field("cwd")?), field("name")?)?;
            // Claude Code 读取 stdout 最后一行作为工作区路径。
            println!("{}", path.display());
        }
        "WorktreeRemove" => claude_remove(Path::new(field("worktree_path")?))?,
        other => bail!(tr!(
            "不支持的 hook 事件 {other}",
            "unsupported hook event {other}"
        )),
    }
    Ok(0)
}

fn git_at(dir: &Path) -> Result<Git> {
    Git::discover(&["-C".into(), dir.into()])
}

fn claude_create(cwd: &Path, name: &str) -> Result<PathBuf> {
    let git = git_at(cwd)?;
    let repo = Repo::at(&git, cwd)?;
    let root = config_root(&repo).unwrap_or_else(|| cwd.to_path_buf());
    let request = name.strip_prefix('#').and_then(|n| n.parse::<u64>().ok());
    let slug = match request {
        Some(n) => format!("pr-{n}"),
        None => name.replace('/', "+"),
    };
    ensure!(
        !slug.is_empty() && !slug.starts_with(['.', '-']) && !slug.contains(['\\', '\0']),
        tr!(
            "无效的 worktree 名称 {name:?}",
            "invalid worktree name {name:?}"
        )
    );
    let path = root.join(CLAUDE_DIR).join("worktrees").join(&slug);
    if path.join(".git").exists() {
        let existing = Repo::at(&git, &path)?;
        ensure!(
            existing.common_dir == repo.common_dir,
            tr!(
                "{} 属于另一个仓库",
                "{} belongs to another repository",
                path.display()
            )
        );
        return Ok(path);
    }

    let branch = format!("worktree-{slug}");
    let mut args: Vec<OsString> = vec!["--quiet".into()];
    if repo.commit(&format!("refs/heads/{branch}")).is_some() {
        // 同名分支可能还有未合并的提交，继续使用它而不是覆盖。
        args.push(path.clone().into());
        args.push(branch.into());
    } else {
        let base = match request {
            Some(n) => fetch_request(&repo, n)?,
            None => base_commit(&git, &repo, &root, cwd)?,
        };
        args.extend(["--no-track", "-b"].map(OsString::from));
        args.push(branch.into());
        args.push(path.clone().into());
        args.push(base.into());
    }
    let failed = |code: i32| {
        tr!(
            "git worktree add 失败（退出码 {code}）",
            "git worktree add failed (exit code {code})"
        )
    };
    let code = match add::run(&git, &args, Overrides::default())? {
        Outcome::Done(code) => code,
        Outcome::Failed(code) => bail!(failed(code)),
        Outcome::PassThrough => {
            let mut native = git.as_user();
            native.args(["worktree", "add"]).args(&args);
            add::hand_over(&git, native.stdout(Stdio::null()))?
        }
    };
    // hook 失败会让退出码非零，但只要工作区存在就仍然可用。
    ensure!(code == 0 || path.join(".git").exists(), failed(code));
    Ok(path)
}

/// 新工作区的起点：默认取远端默认分支，`worktree.baseRef = "head"` 时取当前 HEAD。
fn base_commit(git: &Git, repo: &Repo, root: &Path, cwd: &Path) -> Result<String> {
    const REMOTE_HEAD: &str = "refs/remotes/origin/HEAD";
    if claude_base_ref(root).as_deref() != Some("head") {
        let last = repo
            .common_dir
            .join("FETCH_HEAD")
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if last.elapsed().unwrap_or_default() > FETCH_INTERVAL {
            fetch(repo, &[]);
        }
        if let Some(commit) = repo.commit(REMOTE_HEAD) {
            return Ok(commit);
        }
    }
    cowwt_core::git::cmd::capture_text(git.at(cwd).args(["rev-parse", "HEAD"]))
}

/// 按优先级从低到高读取设置，后者覆盖前者。
fn claude_base_ref(root: &Path) -> Option<String> {
    let project = root.join(CLAUDE_DIR);
    [
        user_home().join(CLAUDE_DIR).join("settings.json"),
        project.join("settings.json"),
        project.join("settings.local.json"),
    ]
    .iter()
    .filter_map(|p| {
        let value: Value = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
        Some(value.pointer("/worktree/baseRef")?.as_str()?.to_owned())
    })
    .next_back()
}

/// 获取 PR / MR 的最新提交，兼容两类托管平台的引用命名。
fn fetch_request(repo: &Repo, number: u64) -> Result<String> {
    for kind in ["pull", "merge-requests"] {
        if fetch(repo, &[&format!("refs/{kind}/{number}/head")]) {
            return repo
                .commit("FETCH_HEAD")
                .with_context(|| pick("无法解析 FETCH_HEAD", "cannot resolve FETCH_HEAD"));
        }
    }
    bail!(tr!(
        "无法从 origin 获取 #{number}",
        "cannot fetch #{number} from origin"
    ))
}

/// 限时、绝不等待输入的 fetch。
fn fetch(repo: &Repo, refs: &[&str]) -> bool {
    let mut cmd: Command = repo.git_cmd();
    cmd.args(["fetch", "--quiet", "origin"])
        .args(refs)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + FETCH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn claude_remove(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    ensure!(
        path.join(".git").is_file() && resolve_git_dir(path).is_some(),
        tr!(
            "{} 不是 linked worktree，拒绝删除",
            "{} is not a linked worktree; refusing to remove it",
            path.display()
        )
    );
    let repo = Repo::at(&git_at(path)?, path)?;
    let branch = repo
        .worktrees()?
        .into_iter()
        .find(|w| cowwt_core::fs::canonical(&w.root) == cowwt_core::fs::canonical(path))
        .and_then(|w| w.branch);
    // 后续命令不能以即将被删除的目录为工作目录。
    let git = git_at(&repo.common_dir)?;
    // 走到这一步时用户已在 Claude Code 里确认删除，且它自己会对工作区加锁，因此需要两次 --force。
    let args = ["--force", "--force"]
        .map(OsString::from)
        .into_iter()
        .chain([path.into()])
        .collect::<Vec<_>>();
    let Outcome::Done(code) = remove::run(&git, &args, None)? else {
        bail!(pick(
            "git worktree remove 未执行",
            "git worktree remove did not run"
        ));
    };
    ensure!(
        code == 0,
        tr!(
            "git worktree remove 失败（退出码 {code}）",
            "git worktree remove failed (exit code {code})"
        )
    );

    let own = path
        .file_name()
        .map(|n| format!("refs/heads/worktree-{}", n.to_string_lossy()));
    if let Some(branch) = branch.filter(|b| Some(b) == own.as_ref()) {
        let merged = repo.default_branches().iter().any(|(_, base)| {
            succeeds(
                repo.git_cmd()
                    .args(["merge-base", "--is-ancestor", &branch, base]),
            )
        });
        let short = branch.trim_start_matches("refs/heads/");
        if merged {
            succeeds(repo.git_cmd().args(["branch", "-q", "-D", "--", short]));
        } else {
            eprintln!(
                "{}",
                tr!(
                    "cowwt: 分支 {short} 含有未合并的提交，已保留",
                    "cowwt: kept branch {short} because it has unmerged commits"
                )
            );
        }
    }
    Ok(())
}
