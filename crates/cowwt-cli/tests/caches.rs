//! 忽略缓存的带入、排除、隔离与路径重定位。

mod common;
use common::*;
use std::path::Path;
use std::process::Command;

fn add(sb: &Sandbox, repo: &Path, name: &str) -> std::path::PathBuf {
    ok(&sb.git(repo, &["worktree", "add", &format!("../{name}")]));
    sb.root.join(name)
}

#[test]
fn warm_mode_brings_ignored_caches_only() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    write(&repo.join("src/m1/node_modules/q/i.js"), "y");
    write(&repo.join("node_modules/dep/.git/HEAD"), "ref");
    // 最后写的才算装完的时刻，之后再新建包就是改动过了。
    write(&repo.join("node_modules/run.pid"), "1");
    write(&repo.join(".env"), "SECRET=1\n");
    write(&repo.join(".env.production"), "未被忽略也不在白名单\n");
    let wt = add(&sb, &repo, "wt");
    assert_eq!(read(&wt.join(".env")), "SECRET=1\n");
    assert!(!wt.join(".env.production").exists());
    assert_eq!(sb.status(&wt), "");
    if sb.supports_cow() {
        assert!(wt.join("node_modules/p/i.js").exists());
        assert!(wt.join("src/m1/node_modules/q/i.js").exists());
        assert!(!wt.join("node_modules/run.pid").exists());
        assert!(!wt.join("node_modules/dep/.git").exists());
        assert!(repo.join("node_modules/dep/.git").exists());
    } else {
        assert!(
            !wt.join("node_modules").exists(),
            "不支持 CoW 时不应拷贝大目录"
        );
    }
}

#[test]
fn caches_not_ignored_by_target_commit_are_skipped() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".gitignore"), "target/\n");
    sb.commit(&repo, "stop ignoring");
    ok(&sb.native(&repo, &["branch", "bare-ignore"]));
    write(&repo.join(".gitignore"), "target/\nnode_modules/\n");
    sb.commit(&repo, "ignore again");
    write(&repo.join("node_modules/p/i.js"), "x");
    ok(&sb.git(&repo, &["worktree", "add", "../wt", "bare-ignore"]));
    assert_eq!(sb.status(&sb.root.join("wt")), "");
}

#[test]
fn repository_configuration() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "a");
    write(&repo.join(".cowwt.toml"), "mode = \"strict\"\n");
    assert!(!add(&sb, &repo, "strict").join(".env").exists());
    ok(&sb.cowwt(&repo, &["add", "--warm", "../forced"]));
    assert!(sb.root.join("forced/.env").exists());

    std::fs::remove_file(repo.join(".cowwt.toml")).unwrap();
    write(&repo.join(".gitignore"), "/private/\n.env\n");
    sb.commit(&repo, "ignore");
    write(&repo.join("private/deep/key.json"), "k");
    write(&repo.join("private/deep/other.json"), "o");
    write(
        &repo.join(".worktreeinclude"),
        "private/deep/key.json\n!.env\n",
    );
    let wt = add(&sb, &repo, "include");
    assert_eq!(read(&wt.join("private/deep/key.json")), "k");
    assert!(!wt.join("private/deep/other.json").exists());
    assert!(!wt.join(".env").exists());
}

#[test]
fn writes_in_the_new_worktree_leave_the_source_untouched() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    for i in 0..50 {
        write(
            &repo.join(format!("node_modules/p{i}/i.js")),
            &"z\n".repeat(4000),
        );
    }
    let before = snapshot(&repo);
    let wt = add(&sb, &repo, "wt");
    for i in 0..50 {
        write(&wt.join(format!("node_modules/p{i}/i.js")), "mutated");
    }
    std::fs::remove_dir_all(wt.join("node_modules/p3")).unwrap();
    assert_eq!(snapshot(&repo), before);
}

#[cfg(unix)]
#[test]
fn absolute_links_and_scripts_point_to_the_new_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let r = repo.to_str().unwrap();
    write(&repo.join("node_modules/.pnpm/a/i.js"), "x");
    let abs =
        |to: &str, at: &str| std::os::unix::fs::symlink(repo.join(to), repo.join(at)).unwrap();
    abs("node_modules/.pnpm/a", "node_modules/a");
    std::os::unix::fs::symlink("/usr/bin/env", repo.join("node_modules/outside")).unwrap();
    std::os::unix::fs::symlink(".pnpm/a", repo.join("node_modules/rel")).unwrap();
    write(
        &repo.join("node_modules/.bin/tool"),
        &format!("#!/bin/sh\nexport NODE_PATH=\"{r}/node_modules/.pnpm:{r}-other\"\n"),
    );
    finish_install(&repo.join("node_modules"));
    let wt = add(&sb, &repo, "wt");
    let w = wt.to_str().unwrap();
    let target = |p: &str| std::fs::read_link(wt.join(p)).unwrap();
    assert_eq!(target("node_modules/a"), wt.join("node_modules/.pnpm/a"));
    assert_eq!(target("node_modules/outside"), Path::new("/usr/bin/env"));
    assert_eq!(target("node_modules/rel"), Path::new(".pnpm/a"));
    assert_eq!(
        read(&wt.join("node_modules/.bin/tool")),
        format!("#!/bin/sh\nexport NODE_PATH=\"{w}/node_modules/.pnpm:{r}-other\"\n")
    );
    let mtime = |d: &Path| {
        d.join("node_modules/.bin/tool")
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
    };
    assert_eq!(mtime(&wt), mtime(&repo));
}

#[cfg(unix)]
#[test]
fn python_virtualenv_works_after_the_move() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || Command::new("python3").arg("-V").output().is_err() {
        return;
    }
    let repo = sb.repo("repo");
    let mut cmd = Command::new("python3");
    // 需要真实 HOME 才能找到版本管理器安装的解释器，因此不使用沙箱环境。
    let made = cmd
        .current_dir(&repo)
        .args(["-m", "venv", ".venv"])
        .output()
        .unwrap();
    if !made.status.success() {
        return;
    }
    // 模拟一次可编辑安装。
    let site = std::fs::read_dir(repo.join(".venv/lib"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("site-packages");
    write(&repo.join("pylib/mymod.py"), "where = __file__\n");
    sb.commit(&repo, "python module");
    write(
        &site.join("editable.pth"),
        &format!("{}\n", repo.join("pylib").display()),
    );
    let wt = add(&sb, &repo, "wt");
    let out = Command::new(wt.join(".venv/bin/pip"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        text(&ok(&out).stdout).contains(wt.to_str().unwrap()),
        "{}",
        text(&out.stdout)
    );
    let out = Command::new(wt.join(".venv/bin/python"))
        .args(["-c", "import mymod; print(mymod.where)"])
        .output()
        .unwrap();
    assert!(text(&ok(&out).stdout).starts_with(wt.to_str().unwrap()));
    let activate = read(&wt.join(".venv/bin/activate"));
    assert!(!activate.contains(&format!("{}/", repo.display())));
}

#[test]
fn cargo_stays_incremental_without_touching_the_source() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers=[\"plain\",\"baked\"]\nresolver=\"2\"\n",
    );
    for (name, body) in [
        ("plain", "pub fn n() -> i32 { 1 }\n"),
        (
            "baked",
            "fn main() { println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n",
        ),
    ] {
        write(
            &repo.join(name).join("Cargo.toml"),
            &format!("[package]\nname=\"{name}\"\nversion=\"0.1.0\"\nedition=\"2021\"\n"),
        );
        let file = if name == "plain" { "lib.rs" } else { "main.rs" };
        write(&repo.join(name).join("src").join(file), body);
    }
    // 使用真实 HOME 下的工具链；无依赖，不需要网络。
    let cargo = |dir: &Path, args: &[&str]| {
        let out = Command::new(env!("CARGO"))
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            // 彩色输出会在单词之间插入控制符，下面的断言就匹配不到了。
            .env("CARGO_TERM_COLOR", "never")
            .args(args)
            .arg("--offline")
            .output()
            .unwrap();
        text(&ok(&out).stderr) + &text(&out.stdout)
    };
    cargo(&repo, &["generate-lockfile"]);
    sb.commit(&repo, "workspace");
    cargo(&repo, &["build"]);
    let before = snapshot(&repo.join("target"));

    let wt = add(&sb, &repo, "wt");
    let log = cargo(&wt, &["build", "-v"]);
    assert!(log.contains("Fresh plain"), "{log}");
    assert!(
        log.contains("Compiling baked"),
        "固化了源路径的单元必须重编: {log}"
    );
    let log = cargo(&wt, &["run", "-q", "-p", "baked"]);
    assert!(Path::new(log.trim()).starts_with(&wt), "{log}");
    write(&wt.join("plain/src/lib.rs"), "pub fn n() -> i32 { 2 }\n");
    assert!(cargo(&wt, &["build", "-v"]).contains("Compiling plain"));
    assert_eq!(snapshot(&repo.join("target")), before);
}
