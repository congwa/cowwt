//! 安装与卸载全局接管。每一步都可重复执行，卸载只撤销自己写入的内容。

use super::{npm, profile};
use crate::cli::SetupArgs;
use anyhow::{Context, Result};
use cowwt_core::config::{home, user_home};
use cowwt_core::fs::{canonical, remove_any, write_atomic};
use cowwt_core::git::cmd::{capture_text, succeeds};
use cowwt_core::git::hooks::{supports_config_hooks, HOOK_NAME};
use cowwt_core::git::Git;
use cowwt_core::repos::{purge_state, registered_repos};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use cowwt_git_shim::SHIM_MARKER;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const GIT_COW: &str = if cfg!(windows) {
    "git-cow.exe"
} else {
    "git-cow"
};
const GIT: &str = if cfg!(windows) { "git.exe" } else { "git" };
const CLAUDE_EVENTS: [&str; 2] = ["WorktreeCreate", "WorktreeRemove"];
const CLAUDE_COMMAND_TAIL: &str = " hook claude";
const CURSOR_COMMAND: &str = "cowwt hook cursor";

pub fn shims_dir() -> PathBuf {
    home().join("shims")
}

pub fn bin_dir() -> PathBuf {
    home().join("bin")
}

/// 当前程序的稳定路径。包管理器会把带版本号的真实文件链接到固定位置，
/// 优先使用 PATH 中指向同一文件的那个入口，这样升级后仍然有效。
fn stable_exe() -> Result<PathBuf> {
    let me = std::env::current_exe().with_context(|| {
        pick(
            "无法确定程序自身位置",
            "cannot determine where this program is located",
        )
    })?;
    let real = canonical(&me);
    let name = if cfg!(windows) { "cowwt.exe" } else { "cowwt" };
    let ours = [shims_dir(), bin_dir()];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let linked = std::env::split_paths(&path)
        .filter(|d| d.is_absolute() && !ours.contains(d))
        .map(|d| d.join(name))
        .find(|p| p.is_file() && canonical(p) == real);
    Ok(linked.unwrap_or(real))
}

/// 逐项汇报改动。
struct Reporter {
    dry_run: bool,
}

impl Reporter {
    fn item(&self, changed: bool, what: &str) {
        let state = match (changed, self.dry_run) {
            (true, true) => pick("将更新", "would update"),
            (true, false) => pick("已更新", "updated"),
            (false, _) => pick("已就绪", "up to date"),
        };
        println!("  {state}  {what}");
    }
}

pub fn install(args: &SetupArgs) -> Result<i32> {
    let git = Git::discover(&[])?;
    let source = npm::Source::of_current_exe();
    let from_npm = source.is_some() || npm::running_copy();
    let exe = if from_npm {
        npm::copy_path()
    } else {
        stable_exe()?
    };
    let report = Reporter {
        dry_run: args.dry_run,
    };
    println!(
        "{}",
        tr!("真实 git: {}", "Real git: {}", git.exe().display())
    );
    println!("cowwt:    {}", exe.display());

    if let Some(source) = &source {
        let changed = source.install(args.dry_run)?;
        report.item(
            changed,
            &tr!(
                "{}（npm 包的独立副本）",
                "{} (separate copy of the npm package)",
                exe.display()
            ),
        );
    } else if !from_npm && !args.dry_run {
        npm::forget()?;
    }
    install_links(&exe, !args.no_shim, &report)?;
    install_profiles(&report)?;
    if cfg!(windows) && !args.dry_run {
        windows_path(true, args.system_path)?;
    }
    if !args.no_git_hook {
        install_git_hook(&git, &exe, &report)?;
    }
    if args.claude_hook {
        install_claude_hook(&exe, &report)?;
    }
    if let Some(repo) = &args.cursor {
        install_cursor(repo, &report)?;
    }

    if args.dry_run {
        println!(
            "{}",
            pick(
                "以上为预览，没有做任何改动。",
                "This was a preview. Nothing was changed."
            )
        );
    } else if args.no_shim {
        println!(
            "{}",
            pick(
                "完成。重新打开终端后可使用 git cow。",
                "Done. Open a new terminal to use git cow."
            )
        );
    } else {
        println!(
            "{}",
            pick(
                "完成。重新打开终端后，所有工具的 git worktree 都会自动走写时复制。",
                "Done. Open a new terminal, and git worktree will use copy-on-write in every tool."
            )
        );
        println!(
            "{}",
            pick(
                "可用 cowwt doctor 检查状态，用 cowwt uninstall 完整撤销。",
                "Run cowwt doctor to check the status, or cowwt uninstall to undo everything."
            )
        );
    }
    Ok(0)
}

fn install_links(exe: &Path, shim: bool, report: &Reporter) -> Result<()> {
    let wanted = [
        (bin_dir().join(GIT_COW), true),
        (shims_dir().join(GIT), shim),
    ];
    // 使用 npm 副本时，git-cow 就是程序本身。
    for (link, enabled) in wanted.into_iter().filter(|(link, _)| link != exe) {
        let current = link.symlink_metadata().is_ok();
        let up_to_date = current && same_program(&link, exe);
        let changed = if enabled { !up_to_date } else { current };
        if changed && !report.dry_run {
            if enabled {
                let dir = link
                    .parent()
                    .with_context(|| pick("无效的安装目录", "invalid install directory"))?;
                std::fs::create_dir_all(dir)?;
                link_program(exe, &link)?;
            } else {
                remove_any(&link)?;
            }
        }
        if enabled || changed {
            report.item(changed, &link.display().to_string());
        }
    }
    if shim && !report.dry_run {
        // 真实 git 的查找逻辑据此跳过本目录。
        std::fs::write(shims_dir().join(SHIM_MARKER), b"")?;
    }
    Ok(())
}

/// 使用符号链接：程序升级后自动生效，程序被删除后 shell 会自动跳过它、找到真实 git。
#[cfg(unix)]
fn link_program(exe: &Path, link: &Path) -> std::io::Result<()> {
    npm::place(link, |tmp| std::os::unix::fs::symlink(exe, tmp))
}

/// Windows 创建符号链接需要额外权限，改用硬链接，跨卷时复制。
#[cfg(windows)]
pub fn link_program(exe: &Path, link: &Path) -> std::io::Result<()> {
    npm::place(link, |tmp| {
        std::fs::hard_link(exe, tmp).or_else(|_| cowwt_core::fs::copy_file(exe, tmp).map(drop))
    })
}

#[cfg(unix)]
fn same_program(link: &Path, exe: &Path) -> bool {
    std::fs::read_link(link).is_ok_and(|t| t == exe)
}

#[cfg(windows)]
fn same_program(link: &Path, exe: &Path) -> bool {
    let read = |p: &Path| std::fs::read(p).ok();
    read(link).is_some_and(|a| Some(a) == read(exe))
}

/// 单引号包裹的 POSIX shell 字面量；Windows 路径转成 MSYS 写法。
fn sh_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = if cfg!(windows) {
        let slashed = text.replace('\\', "/");
        match slashed.split_once(":/") {
            Some((drive, rest)) => format!("/{}/{rest}", drive.to_lowercase()),
            None => slashed,
        }
    } else {
        text.into_owned()
    };
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn env_sh() -> String {
    let mut out =
        String::from("# Generated by cowwt setup. Puts the cowwt directories first in PATH.\n");
    // 后处理的排在更前面：shims 必须先于其他任何目录。
    for dir in [bin_dir(), shims_dir()] {
        let q = sh_quote(&dir);
        out.push_str(&format!(
            "case \"$PATH\" in\n  {q}|{q}:*) ;;\n  *) PATH={q}:\"$PATH\" ;;\nesac\n"
        ));
    }
    out + "export PATH\n"
}

fn env_fish() -> String {
    let quote = |p: PathBuf| format!("'{}'", p.to_string_lossy().replace('\'', r"\'"));
    format!(
        "# Generated by cowwt setup.\nset -gx PATH {} {} $PATH\n",
        quote(shims_dir()),
        quote(bin_dir())
    )
}

fn env_ps1() -> String {
    let quote = |p: PathBuf| format!("'{}'", p.to_string_lossy().replace('\'', "''"));
    format!(
        "# Generated by cowwt setup.\n$env:PATH = (@({}, {}) + ($env:PATH -split [IO.Path]::PathSeparator)) -join [IO.Path]::PathSeparator\n",
        quote(shims_dir()),
        quote(bin_dir())
    )
}

fn install_profiles(report: &Reporter) -> Result<()> {
    let env = home().join("env.sh");
    if !report.dry_run {
        write_atomic(&env, env_sh().as_bytes())?;
    }
    let q = sh_quote(&env);
    let body = format!("[ -f {q} ] && . {q}");
    for target in profile::posix_targets() {
        if target.create || target.path.exists() {
            let changed = profile::inject(&target.path, &body, report.dry_run)?;
            report.item(changed, &target.path.display().to_string());
        }
    }
    if let Some(file) = profile::fish_file() {
        let text = env_fish();
        let changed = std::fs::read_to_string(&file).ok().as_deref() != Some(&text);
        if changed && !report.dry_run {
            write_atomic(&file, text.as_bytes())?;
        }
        report.item(changed, &file.display().to_string());
    }
    let ps1 = home().join("env.ps1");
    for path in powershell_profiles() {
        if !report.dry_run {
            write_atomic(&ps1, env_ps1().as_bytes())?;
        }
        let quoted = ps1.to_string_lossy().replace('\'', "''");
        let body = format!("if (Test-Path '{quoted}') {{ . '{quoted}' }}");
        let changed = profile::inject(&path, &body, report.dry_run)?;
        report.item(changed, &path.display().to_string());
    }
    Ok(())
}

/// Windows PowerShell 与 PowerShell 7 各有自己的启动文件，位置可能被重定向到 OneDrive。
fn powershell_profiles() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    [("powershell", "WindowsPowerShell"), ("pwsh", "PowerShell")]
        .iter()
        .filter_map(|(shell, folder)| {
            let mut cmd = std::process::Command::new(shell);
            cmd.args([
                "-NoProfile",
                "-Command",
                "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $PROFILE.CurrentUserAllHosts",
            ]);
            let path = capture_text(&mut cmd).ok()?;
            // “文档”目录还不存在时，Windows PowerShell 给出空值，此时使用默认位置。
            Some(if path.is_empty() {
                let documents = user_home().join("Documents");
                documents.join(folder).join("profile.ps1")
            } else {
                path.into()
            })
        })
        .collect()
}

/// 调整注册表中的 PATH。系统级 PATH 优先于用户级，需要通过 UAC 提权修改。
fn windows_path(add: bool, machine: bool) -> Result<()> {
    let ours = [shims_dir(), bin_dir()]
        .map(|p| format!("'{}'", p.to_string_lossy().replace('\'', "''")))
        .join(",");
    let script = |scope: &str| {
        let prefix = if add { "$ours + " } else { "" };
        format!(
            "$ours = @({ours}); $old = [Environment]::GetEnvironmentVariable('PATH', '{scope}'); \
             $rest = @($old -split ';' | Where-Object {{ $_ -and ($ours -notcontains $_) }}); \
             $new = ({prefix}$rest) -join ';'; \
             if ($new -ne $old) {{ [Environment]::SetEnvironmentVariable('PATH', $new, '{scope}') }}"
        )
    };
    let run = |args: &[&str]| -> Result<()> {
        let ok = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command"])
            .args(args)
            .status()
            .with_context(|| pick("无法执行 powershell", "cannot run powershell"))?
            .success();
        anyhow::ensure!(ok, pick("调整 PATH 失败", "could not change PATH"));
        Ok(())
    };
    run(&[&script("User")])?;
    if machine {
        let inner = script("Machine").replace('\'', "''");
        run(&[&format!(
            "Start-Process powershell -Verb RunAs -Wait -ArgumentList '-NoProfile','-Command','{inner}'"
        )])?;
    }
    Ok(())
}

fn machine_path_has_shims() -> bool {
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-Command",
        "[Environment]::GetEnvironmentVariable('PATH', 'Machine')",
    ]);
    capture_text(&mut cmd).is_ok_and(|p| p.contains(&*shims_dir().to_string_lossy()))
}

/// git 对每次切换分支都会触发 post-checkout，因此先由 shell 判断是否为新工作区，
/// 其余情况不启动任何进程；cowwt 已被删除时同样静默跳过。
fn git_hook_command(exe: &Path) -> String {
    let q = sh_quote(exe);
    format!(
        "f() {{ case \"$1\" in *[!0]*) ;; *) test -x {q} && {q} hook post-checkout \"$@\" ;; esac; :; }}; f"
    )
}

fn install_git_hook(git: &Git, exe: &Path, report: &Reporter) -> Result<()> {
    if !supports_config_hooks(git, &user_home()) {
        println!(
            "{}", pick("  已跳过  post-checkout 兜底（当前 git 版本不支持配置式 hook，需要 2.54 或更高）", "  skipped  post-checkout fallback (this git does not support config-based hooks; 2.54 or later required)"));
        return Ok(());
    }
    let mut changed = false;
    for (key, value) in [
        ("command", git_hook_command(exe)),
        ("event", "post-checkout".to_owned()),
    ] {
        let key = format!("hook.{HOOK_NAME}.{key}");
        let current = capture_text(
            git.at(&user_home())
                .args(["config", "--global", "--get", &key]),
        );
        if current.ok().as_deref() == Some(&value) {
            continue;
        }
        changed = true;
        if !report.dry_run {
            anyhow::ensure!(
                succeeds(git.at(&user_home()).args([
                    "config",
                    "--global",
                    "--replace-all",
                    &key,
                    &value
                ])),
                tr!(
                    "无法写入 git 全局配置 {key}",
                    "cannot write the global git setting {key}"
                )
            );
        }
    }
    report.item(
        changed,
        pick(
            "git 全局配置 hook.cowwt（兜底直接调用真实 git 的工具）",
            "global git setting hook.cowwt (covers tools that call the real git directly)",
        ),
    );
    Ok(())
}

pub fn claude_settings() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| user_home().join(".claude"), PathBuf::from)
        .join("settings.json")
}

fn is_ours(entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h.get("command").and_then(Value::as_str).is_some_and(|c| {
                    (c.contains("cowwt") || c.contains("git-cow"))
                        && c.ends_with(CLAUDE_COMMAND_TAIL)
                })
            })
        })
}

fn install_claude_hook(exe: &Path, report: &Reporter) -> Result<()> {
    let file = claude_settings();
    let old = read_json(&file)?;
    let mut new = old.clone();
    let command = format!("{}{CLAUDE_COMMAND_TAIL}", sh_quote(exe));
    let hooks = new
        .as_object_mut()
        .and_then(|o| {
            o.entry("hooks")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        })
        .with_context(|| {
            tr!(
                "{} 的结构不符合预期",
                "{} has an unexpected structure",
                file.display()
            )
        })?;
    for event in CLAUDE_EVENTS {
        let list = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| {
                tr!(
                    "{} 中的 {event} 不是数组",
                    "{event} in {} is not an array",
                    file.display()
                )
            })?;
        list.retain(|e| !is_ours(e));
        if !list.is_empty() {
            println!(
                "{}",
                tr!(
                    "  已跳过  {}：已有其他 {event} hook",
                    "  skipped  {}: another {event} hook already exists",
                    file.display()
                )
            );
            return Ok(());
        }
        list.push(json!({ "hooks": [{ "type": "command", "command": command }] }));
    }
    save_json(&file, &old, &new, report)
}

fn install_cursor(repo: &Path, report: &Reporter) -> Result<()> {
    let file = repo.join(".cursor").join("worktrees.json");
    let old = read_json(&file)?;
    let mut new = old.clone();
    let object = new.as_object_mut().with_context(|| {
        tr!(
            "{} 的结构不符合预期",
            "{} has an unexpected structure",
            file.display()
        )
    })?;
    let keys = [
        "setup-worktree",
        "setup-worktree-unix",
        "setup-worktree-windows",
    ];
    if !keys.iter().any(|k| object.contains_key(*k)) {
        object.insert(keys[0].into(), json!([]));
    }
    for key in keys {
        match object.get_mut(key) {
            Some(Value::Array(list)) => {
                if !list.iter().any(|c| c == CURSOR_COMMAND) {
                    // 放在最前：后续的安装命令可以直接利用已有依赖。
                    list.insert(0, json!(CURSOR_COMMAND));
                }
            }
            Some(_) => println!(
                "{}", tr!("  请手动处理  {} 的 {key} 是脚本文件，请在脚本开头加入 {CURSOR_COMMAND}", "  action needed  {key} in {} is a script file. Add {CURSOR_COMMAND} at the start of that script",
                file.display()
            )),
            None => {}
        }
    }
    save_json(&file, &old, &new, report)
}

fn read_json(file: &Path) -> Result<Value> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
            tr!(
                "{} 不是有效的 JSON，未作改动",
                "{} is not valid JSON; left unchanged",
                file.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

fn save_json(file: &Path, old: &Value, new: &Value, report: &Reporter) -> Result<()> {
    let changed = old != new;
    if changed && !report.dry_run {
        profile::backup(file)?;
        write_atomic(file, (serde_json::to_string_pretty(new)? + "\n").as_bytes())?;
    }
    report.item(changed, &file.display().to_string());
    Ok(())
}

pub fn uninstall() -> Result<i32> {
    let git = Git::discover(&[])?;
    let mut failed = false;
    let done = |what: String| println!("{}", tr!("  已移除  {what}", "  removed  {what}"));

    for target in profile::posix_targets() {
        if profile::remove(&target.path)? {
            done(target.path.display().to_string());
        }
    }
    for path in powershell_profiles() {
        if profile::remove(&path)? {
            done(path.display().to_string());
        }
    }
    if let Some(file) = profile::fish_file().filter(|f| f.exists()) {
        remove_any(&file)?;
        done(file.display().to_string());
    }
    if cfg!(windows) {
        windows_path(false, machine_path_has_shims())?;
    }
    let section = format!("hook.{HOOK_NAME}");
    if succeeds(
        git.at(&user_home())
            .args(["config", "--global", "--remove-section", &section]),
    ) {
        done(tr!(
            "git 全局配置 {section}",
            "global git setting {section}"
        ));
    }
    if remove_claude_hook()? {
        done(claude_settings().display().to_string());
    }
    for repo in registered_repos() {
        if !repo.is_dir() {
            continue;
        }
        match purge_state(&git, &repo) {
            Ok(()) => done(repo.join("cowwt").display().to_string()),
            Err(e) => {
                failed = true;
                eprintln!(
                    "{}",
                    tr!(
                        "  未能清理  {}: {e:#}",
                        "  could not clean up  {}: {e:#}",
                        repo.display()
                    )
                );
            }
        }
    }
    if failed {
        // 保留仓库登记，解决占用后可以再次执行。
        remove_any(&shims_dir())?;
        eprintln!("{}", pick("部分仓库没有清理。等正在运行的 cowwt 操作结束、关闭使用缓存挂载的进程后，请再次运行 cowwt uninstall。", "Some repositories were not cleaned up. Wait for running cowwt operations to finish, close the processes using cache mounts, and run cowwt uninstall again."));
        return Ok(1);
    }
    remove_home()?;
    println!(
        "{}",
        pick(
            "完成。所有工作区都没有改动。",
            "Done. No worktree was changed."
        )
    );
    let exe = std::env::current_exe()?;
    if exe.exists() {
        println!(
            "{}",
            tr!(
                "如需删除程序本身，请用安装时的方式移除 {}",
                "To delete the program itself, remove {} the same way you installed it",
                exe.display()
            )
        );
    }
    Ok(0)
}

fn remove_claude_hook() -> Result<bool> {
    let file = claude_settings();
    let Ok(old) = read_json(&file) else {
        return Ok(false);
    };
    let mut new = old.clone();
    if let Some(hooks) = new.get_mut("hooks").and_then(Value::as_object_mut) {
        for event in CLAUDE_EVENTS {
            if let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) {
                let before = list.len();
                list.retain(|e| !is_ours(e));
                if list.is_empty() && before > 0 {
                    hooks.shift_remove(event);
                }
            }
        }
        if hooks.is_empty() && old != new {
            if let Some(root) = new.as_object_mut() {
                root.shift_remove("hooks");
            }
        }
    }
    if old == new {
        return Ok(false);
    }
    write_atomic(
        &file,
        (serde_json::to_string_pretty(&new)? + "\n").as_bytes(),
    )?;
    Ok(true)
}

/// 删除数据目录，但保留用户自己写的全局配置。
fn remove_home() -> Result<()> {
    let dir = home();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    let mut kept = false;
    for entry in entries {
        let entry = entry?;
        if entry.file_name() == "config.toml" {
            kept = true;
        } else if let Err(e) = remove_any(&entry.path()) {
            // Windows 无法删除正在运行的程序。
            kept = true;
            eprintln!(
                "{}",
                tr!(
                    "  未能删除  {}: {e}",
                    "  could not delete  {}: {e}",
                    entry.path().display()
                )
            );
        }
    }
    if kept {
        println!("{}", tr!("  已保留  {}", "  kept  {}", dir.display()));
    } else {
        std::fs::remove_dir(&dir)?;
    }
    Ok(())
}
