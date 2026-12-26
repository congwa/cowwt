//! 查询不了的进程：它们可能打开着文件，去重时不能当作没有人持有。
//!
//! 单独放在一个测试程序里：以其他用户身份运行的进程存在期间，本机所有的去重都会跳过
//! 文件，不能与别的去重测试同时进行。
#![cfg(target_os = "macos")]

mod common;

use common::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::process::{Command, Stdio};

/// 需要不用输入密码的 `sudo`，没有时跳过。
#[test]
fn files_held_by_a_process_of_another_user_are_not_replaced() {
    let sudo = Command::new("sudo")
        .args(["-n", "true"])
        .stderr(Stdio::null())
        .status();
    let sb = Sandbox::new();
    if !sudo.is_ok_and(|s| s.success()) || !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    let wt = sb.root.join("wt");
    let file = wt.join("src/m1/f1.txt");
    let before = read(&file);
    let inode = file.metadata().unwrap().ino();
    // 以 root 身份打开文件准备追加，收到一行输入后写入并退出。
    let script = r#"exec 3>>"$0"; echo ready; read line; echo late >&3"#;
    let mut holder = Command::new("sudo")
        .args(["-n", "sh", "-c", script])
        .arg(&file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    let mut said = BufReader::new(holder.stdout.take().unwrap());
    said.read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    // 这里要看的正是不忽略它们时的行为。
    let compact = || {
        let mut cmd = Command::new(EXE);
        sb.env(&mut cmd, &repo);
        cmd.env_remove("COWWT_IGNORE_UNLISTED")
            .args(["compact", "--fast", wt.to_str().unwrap()])
            .output()
            .unwrap()
    };
    let named = format!("{} sudo", holder.id());
    let out = compact();
    let report = format!("{}{}", text(&out.stdout), text(&out.stderr));
    holder.stdin.take().unwrap().write_all(b"go\n").unwrap();
    assert!(holder.wait().unwrap().success());

    ok(&out);
    assert!(
        report.contains(&named) && report.contains("新共享 0 个文件"),
        "{report}"
    );
    assert_eq!(file.metadata().unwrap().ino(), inode, "文件被换掉了");
    // 它之后写入的内容必须出现在路径上的文件里。
    assert_eq!(read(&file), format!("{before}late\n"));
    assert!(!sb.state(&repo).join("recovered").exists());

    // 那个进程结束之后不再因为它而跳过；机器上没有别的这类进程时，照常去重。
    ok(&sb.native(&wt, &["checkout", "-q", "--", "src/m1/f1.txt"]));
    let out = compact();
    let report = format!("{}{}", text(&ok(&out).stdout), text(&out.stderr));
    assert!(!report.contains(&named), "{report}");
    if !report.contains("sudo") {
        assert!(!report.contains("新共享 0 个文件"), "{report}");
    }
    // 用户担保之后，即使有这类进程也照常去重。
    let mut holder = Command::new("sudo")
        .args(["-n", "sh", "-c", "echo ready; read line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let mut cmd = Command::new(EXE);
    sb.env(&mut cmd, &repo);
    let out = cmd
        .env("COWWT_IGNORE_UNLISTED", "1")
        .args(["compact", "--fast", wt.to_str().unwrap()])
        .output()
        .unwrap();
    drop(holder.stdin.take());
    holder.wait().unwrap();
    let report = format!("{}{}", text(&ok(&out).stdout), text(&out.stderr));
    assert!(
        !report.contains("sudo") && !report.contains("新共享 0 个文件"),
        "{report}"
    );
}
