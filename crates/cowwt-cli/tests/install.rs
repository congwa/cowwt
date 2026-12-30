//! setup / uninstall 与各工具的 hook 协议。

mod common;
use common::*;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn hook(sb: &Sandbox, dir: &Path, json: &str) -> Output {
    let mut cmd = Command::new(EXE);
    sb.env(&mut cmd, dir);
    let mut child = cmd
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(json.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn event(name: &str, cwd: &Path, key: &str, value: &str) -> String {
    format!(
        "{{\"hook_event_name\":{name:?},\"cwd\":{:?},{key:?}:{value:?}}}",
        cwd.to_str().unwrap()
    )
}

/// 启动文件与设置由 dotfiles 仓库管理、只是链接：备份的是原来的内容，不是链接。
#[cfg(unix)]
#[test]
fn backups_hold_what_links_point_to() {
    let sb = Sandbox::new();
    let files = [
        (".zshrc", "..", "zshrc", "export A=1\n"),
        (
            ".claude/settings.json",
            "../..",
            "settings.json",
            "{\"theme\":\"dark\"}\n",
        ),
    ];
    for (at, up, name, content) in files {
        write(&sb.root.join("dotfiles").join(name), content);
        let at = sb.home.join(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        link(&Path::new(up).join("dotfiles").join(name), &at);
        assert_eq!(read(&at), content);
    }
    ok(&sb.cowwt(&sb.root, &["setup", "--claude-hook"]));
    let backups = sb.home.join(".cowwt/backups");
    for (at, _, name, content) in files {
        let at = sb.home.join(at);
        assert!(at.is_symlink());
        assert_ne!(read(&at), content);
        let all = std::fs::read_dir(&backups).unwrap().map(|e| e.unwrap());
        let mut mine = all.filter(|e| e.file_name().to_string_lossy().starts_with(name));
        let kept = mine.next().unwrap_or_else(|| panic!("没有备份 {name}"));
        assert!(kept.file_type().unwrap().is_file(), "{name}");
        assert_eq!(read(&kept.path()), content);
    }
}

#[cfg(unix)]
#[test]
fn setup_and_uninstall_round_trip() {
    let sb = Sandbox::new();
    std::fs::remove_dir_all(sb.home.join(".cowwt")).unwrap();
    let rc = "export A=1\n";
    for f in [".zshrc", ".bashrc", ".profile"] {
        write(&sb.home.join(f), rc);
    }
    let settings =
        "{\n  \"theme\": \"dark\",\n  \"env\": {\n    \"Z\": \"1\",\n    \"A\": \"2\"\n  }\n}\n";
    write(&sb.home.join(".claude/settings.json"), settings);
    let gitconfig = read(&sb.home.join(".gitconfig"));
    let before = snapshot(&sb.home);

    ok(&sb.cowwt(&sb.root, &["setup", "--dry-run"]));
    assert_eq!(snapshot(&sb.home), before, "预览不能产生改动");
    ok(&sb.cowwt(&sb.root, &["setup"]));
    assert_eq!(
        read(&sb.home.join(".claude/settings.json")),
        settings,
        "默认不改动 Claude Code 设置"
    );
    ok(&sb.cowwt(&sb.root, &["setup", "--claude-hook"]));
    let after = read(&sb.home.join(".zshrc"));
    ok(&sb.cowwt(&sb.root, &["setup", "--claude-hook"]));
    assert_eq!(read(&sb.home.join(".zshrc")), after, "重复执行应当不变");
    assert_eq!(after.matches(">>> cowwt >>>").count(), 1);
    assert!(read(&sb.home.join(".claude/settings.json")).contains("hook claude"));

    // 新开的 shell 应当优先使用 shim，并能识别 git cow。
    for shell in ["bash", "zsh"] {
        let mut cmd = Command::new(shell);
        sb.env(&mut cmd, &sb.root);
        let path = std::env::var_os("PATH").unwrap();
        cmd.env("PATH", path)
            .args(["-ic", "command -v git; git cow --version; git cow doctor"]);
        let Ok(out) = cmd.output() else { continue };
        let out = text(&out.stdout);
        assert!(
            out.contains(sb.shims().join("git").to_str().unwrap()),
            "{shell}: {out}"
        );
        assert!(out.contains("cowwt 0."), "{shell}: {out}");
        assert!(out.contains("[正常] 透明接管"), "{shell}: {out}");
    }

    // 有业务工作区和基线时卸载，工作区必须原封不动。
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    if sb.supports_cow() {
        ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    }
    let wt = snapshot(&sb.root.join("wt"));
    write(
        &sb.home.join(".bashrc"),
        &(read(&sb.home.join(".bashrc")) + "export LATER=1\n"),
    );
    ok(&sb.cowwt(&sb.root, &["uninstall"]));
    assert!(!sb.home.join(".cowwt").exists());
    assert!(!repo.join(".git/cowwt/baseline").exists());
    assert_eq!(snapshot(&sb.root.join("wt")), wt);
    assert_eq!(read(&sb.home.join(".zshrc")), rc);
    assert_eq!(
        read(&sb.home.join(".bashrc")),
        "export A=1\nexport LATER=1\n"
    );
    assert_eq!(read(&sb.home.join(".claude/settings.json")), settings);
    assert_eq!(read(&sb.home.join(".gitconfig")).trim(), gitconfig.trim());
    assert!(
        !sb.home.join(".zshenv").exists(),
        "setup 新建的文件应当删除"
    );
}

#[cfg(unix)]
#[test]
fn git_hook_covers_tools_that_call_git_directly() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "S=1");
    let out = text(&ok(&sb.cowwt(&sb.root, &["setup", "--no-shim"])).stdout);
    if out.contains("不支持配置式 hook") {
        return;
    }
    let real = cowwt_git_shim::find_real_git().unwrap();
    let direct = |args: &[&str]| {
        let mut cmd = Command::new(&real);
        sb.env(&mut cmd, &repo);
        ok(&cmd.args(args).output().unwrap()).clone()
    };
    direct(&["worktree", "add", "../wt"]);
    assert_eq!(read(&sb.root.join("wt/.env")), "S=1");
    // 从另一个工作区创建时，按设置取自那里；hook 自己的当前目录已经是新工作区。
    let other = sb.root.join("wt");
    write(&other.join(".env"), "S=other");
    let make = |args: &[&str], dir: &Path| {
        let mut cmd = Command::new(&real);
        sb.env(&mut cmd, dir);
        ok(&cmd.args(args).output().unwrap()).clone()
    };
    make(&["worktree", "add", "--detach", "../main1"], &other);
    assert_eq!(read(&sb.root.join("main1/.env")), "S=1");
    write(
        &sb.home.join(".cowwt/config.toml"),
        "[copy_ignored]\nlocal_from = \"current\"\n",
    );
    let at = other.to_str().unwrap();
    make(&["worktree", "add", "--detach", "../cur1"], &other);
    make(
        &["worktree", "add", "--detach", "../../cur2"],
        &other.join("src"),
    );
    make(
        &["-C", at, "worktree", "add", "--detach", "../cur3"],
        &sb.root,
    );
    make(&["worktree", "add", "--detach", "../cur4"], &repo);
    for (name, want) in [
        ("cur1", "S=other"),
        ("cur2", "S=other"),
        ("cur3", "S=other"),
        ("cur4", "S=1"),
    ] {
        assert_eq!(read(&sb.root.join(name).join(".env")), want, "{name}");
    }
    // 普通的切换分支不触发，明确绕过时也不触发。
    direct(&["checkout", "-q", "-b", "other"]);
    ok(&sb.native(&repo, &["worktree", "add", "../raw"]));
    assert!(!sb.root.join("raw/.env").exists());
}

#[test]
fn claude_worktree_protocol() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "S=1");
    let create = event("WorktreeCreate", &repo, "name", "feat/one");
    let out = hook(&sb, &repo, &create);
    let worktrees = repo.join(".claude").join("worktrees");
    let path = worktrees.join("feat+one");
    assert_eq!(text(&ok(&out).stdout), format!("{}\n", path.display()));
    assert_eq!(read(&path.join(".env")), "S=1");
    assert_eq!(
        text(&sb.native(&path, &["branch", "--show-current"]).stdout),
        "worktree-feat+one\n"
    );
    // 同名再次创建时复用。
    assert_eq!(
        text(&ok(&hook(&sb, &repo, &create)).stdout),
        format!("{}\n", path.display())
    );

    // 未合并的提交不能随工作区一起丢失。
    write(&path.join("work.txt"), "w");
    sb.commit(&path, "work");
    ok(&hook(
        &sb,
        &repo,
        &event(
            "WorktreeRemove",
            &repo,
            "worktree_path",
            path.to_str().unwrap(),
        ),
    ));
    assert!(!path.exists());
    let branches = || text(&sb.native(&repo, &["branch", "--list", "worktree-*"]).stdout);
    assert!(branches().contains("worktree-feat+one"));
    ok(&hook(&sb, &repo, &create));
    assert_eq!(read(&path.join("work.txt")), "w");

    ok(&hook(
        &sb,
        &repo,
        &event("WorktreeCreate", &repo, "name", "clean"),
    ));
    let clean = worktrees.join("clean");
    ok(&hook(
        &sb,
        &repo,
        &event(
            "WorktreeRemove",
            &repo,
            "worktree_path",
            clean.to_str().unwrap(),
        ),
    ));
    assert!(!branches().contains("worktree-clean"));

    for bad in ["../evil", "", ".."] {
        assert!(
            !hook(&sb, &repo, &event("WorktreeCreate", &repo, "name", bad))
                .status
                .success(),
            "{bad:?}"
        );
    }
    let main = event(
        "WorktreeRemove",
        &repo,
        "worktree_path",
        repo.to_str().unwrap(),
    );
    assert!(!hook(&sb, &repo, &main).status.success());
    assert!(repo.join("a.txt").exists());
}

#[test]
fn cursor_project_file() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let file = repo.join(".cursor/worktrees.json");
    write(&file, "{\"setup-worktree\": [\"npm ci\"]}");
    ok(&sb.cowwt(
        &sb.root,
        &["setup", "--no-shim", "--no-git-hook", "--cursor", "repo"],
    ));
    let once = read(&file);
    assert!(once.find("cowwt hook cursor").unwrap() < once.find("npm ci").unwrap());
    ok(&sb.cowwt(
        &sb.root,
        &["setup", "--no-shim", "--no-git-hook", "--cursor", "repo"],
    ));
    assert_eq!(read(&file), once);

    write(&repo.join(".env"), "S=1");
    ok(&sb.native(&repo, &["worktree", "add", "../wt"]));
    ok(&sb.cowwt(&sb.root.join("wt"), &["hook", "cursor"]));
    assert_eq!(read(&sb.root.join("wt/.env")), "S=1");

    // Cursor 用环境变量说明来源；没有时说明改用了主工作区。
    write(&sb.root.join("wt/.env"), "S=wt");
    write(
        &sb.home.join(".cowwt/config.toml"),
        "[copy_ignored]\nlocal_from = \"current\"\n",
    );
    for (name, told, want) in [("told", true, "S=wt"), ("untold", false, "S=1")] {
        let dir = sb.root.join(name);
        ok(&sb.native(
            &repo,
            &["worktree", "add", "--detach", dir.to_str().unwrap()],
        ));
        let mut cmd = Command::new(EXE);
        sb.env(&mut cmd, &dir);
        cmd.env_remove("ROOT_WORKTREE_PATH");
        if told {
            cmd.env("ROOT_WORKTREE_PATH", sb.root.join("wt"));
        }
        let out = cmd.args(["hook", "cursor"]).output().unwrap();
        ok(&out);
        assert_eq!(read(&dir.join(".env")), want);
        let warned = text(&out.stderr).contains("无法确定命令在哪个工作区执行");
        assert_eq!(warned, !told, "{}", text(&out.stderr));
    }
}

#[test]
fn missing_program_falls_back_to_real_git() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let shim = sb
        .shims()
        .join(if cfg!(windows) { "git.exe" } else { "git" });
    std::fs::remove_file(&shim).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/nonexistent/cowwt", &shim).unwrap();
    let mut cmd = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    sb.env(&mut cmd, &repo);
    cmd.args([
        if cfg!(windows) { "/C" } else { "-c" },
        "git rev-parse --is-inside-work-tree",
    ]);
    assert_eq!(text(&ok(&cmd.output().unwrap()).stdout).trim(), "true");
}

/// 仿照 npm 的目录结构放置程序包，返回启动脚本的位置。
#[cfg(unix)]
fn npm_package(dir: &Path, version: &str) -> std::path::PathBuf {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let platform = dir.join(format!("node_modules/cowwt-{os}-{arch}"));
    write(
        &platform.join("package.json"),
        &format!("{{\"version\":{version:?}}}"),
    );
    std::fs::create_dir_all(platform.join("bin")).unwrap();
    cowwt_core::fs::copy_file(Path::new(EXE), &platform.join("bin/cowwt")).unwrap();
    let script = dir.join("node_modules/cowwt/bin/cowwt.js");
    write(&script, "");
    script
}

#[cfg(unix)]
#[test]
fn npm_install_keeps_an_independent_copy() {
    let sb = Sandbox::new();
    let copy = sb.home.join(".cowwt/bin/git-cow");
    let record = sb.home.join(".cowwt/npm.json");
    let version = env!("CARGO_PKG_VERSION");
    let run = |exe: &Path, entry: &Path, args: &[&str]| {
        let mut cmd = Command::new(exe);
        sb.env(&mut cmd, &sb.root);
        cmd.env("COWWT_NPM_ENTRY", entry).args(args);
        ok(&cmd.output().unwrap()).clone()
    };
    let program = |script: &Path| {
        let modules = script.ancestors().nth(3).unwrap();
        let dir = std::fs::read_dir(modules).unwrap().flatten();
        dir.map(|e| e.path().join("bin/cowwt"))
            .find(|p| p.is_file())
            .unwrap()
    };

    // pnpm：真实文件在带版本号的目录里，应当记住不带版本号的链接。
    let base = sb.root.join("global");
    let script = npm_package(&base.join(".pnpm/cowwt@1"), version);
    let link = base.join("node_modules/cowwt");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(script.ancestors().nth(2).unwrap(), &link).unwrap();
    let exe = program(&script);
    run(&exe, &script, &["setup", "--dry-run"]);
    assert!(!record.exists(), "预览不能产生改动");
    run(&exe, &script, &["setup"]);
    assert!(copy.symlink_metadata().unwrap().is_file());
    assert!(
        read(&record).contains(link.join("bin/cowwt.js").to_str().unwrap()),
        "{}",
        read(&record)
    );

    // 包升级到一半、新版本装不上时，继续用当前版本，不为此输出提示。
    let manifest = exe.ancestors().nth(2).unwrap().join("package.json");
    let before = read(&manifest);
    write(&manifest, &before.replace(version, "99.0.0"));
    let upgrading = sb.repo("upgrading");
    let out = sb.git(&upgrading, &["worktree", "add", "../u"]);
    let said = text(&ok(&out).stderr);
    assert!(!said.contains("警告"), "{said}");
    assert!(read(&record).contains(version), "{}", read(&record));
    write(&manifest, &before);

    // 包没有了，接管照常工作，也能用副本重新启用。
    std::fs::remove_dir_all(&base).unwrap();
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "S=1");
    run(&copy, Path::new(""), &["setup"]);
    ok(&sb.git(&repo, &["worktree", "add", "../a"]));
    assert_eq!(read(&sb.root.join("a/.env")), "S=1");

    // 改用其他安装方式后不再跟随 npm。
    ok(&sb.cowwt(&sb.root, &["setup"]));
    assert!(!record.exists());
    assert!(copy.symlink_metadata().unwrap().is_symlink());
    ok(&sb.git(&repo, &["worktree", "add", "../b"]));
    assert_eq!(read(&sb.root.join("b/.env")), "S=1");
}

#[test]
fn messages_follow_the_language_setting() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    let run = |lang: &[(&str, &str)], args: &[&str]| {
        let mut cmd = Command::new(EXE);
        sb.env(&mut cmd, &repo);
        cmd.env_remove("COWWT_LANG")
            .env_remove("LC_ALL")
            .env("COWWT_VERBOSE", "1")
            .envs(lang.iter().copied());
        let out = cmd.args(args).output().unwrap();
        text(&out.stdout) + &text(&out.stderr)
    };
    let chinese = |s: &str| s.chars().any(|c| ('\u{3000}'..='\u{9fff}').contains(&c));

    let english = [("LANG", "en_US.UTF-8")];
    for args in [
        &["--help"][..],
        &["setup", "--help"],
        &["add", "--help"],
        &["remove", "--help"],
        &["compact", "--help"],
        &["baseline", "refresh", "--help"],
        &["overlay", "--help"],
        &["hook", "--help"],
        &["doctor", "--help"],
        &["setup", "--dry-run"],
        &["doctor"],
        &["add", "../wt"],
        &["compact", "--all"],
        &["compact", "/"],
        &["baseline", "refresh"],
        &["baseline", "status"],
        &["baseline", "clear"],
        &["overlay", "list"],
        &["stats"],
        &["remove", "../wt"],
        &["hook", "claude"],
    ] {
        let out = run(&english, args);
        assert!(!chinese(&out), "{args:?}: {out}");
    }
    // 专用变量优先于系统的语言环境。
    for lang in [
        &[("LANG", "zh_CN.UTF-8")][..],
        &[("LANG", "en_US.UTF-8"), ("COWWT_LANG", "zh")],
        &[("LANG", "zh_CN.UTF-8"), ("LC_ALL", "")],
    ] {
        assert!(chinese(&run(lang, &["doctor"])), "{lang:?}");
    }
    let forced = [("LANG", "zh_CN.UTF-8"), ("COWWT_LANG", "en")];
    assert!(!chinese(&run(&forced, &["doctor"])));
}
