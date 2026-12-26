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
    let out = compact();
    let report = format!("{}{}", text(&out.stdout), text(&out.stderr));
    holder.stdin.take().unwrap().write_all(b"go\n").unwrap();
    assert!(holder.wait().unwrap().success());

    ok(&out);
    // 全部跳过并计入“使用中”，不打扰用户：那个进程结束之后，下一次运行自然会处理。
    assert!(
        report.contains("新共享 0 个文件") && report.contains("使用中 40 个"),
        "{report}"
    );
    assert!(
        !report.contains("警告") && !report.contains("sudo"),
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
    assert!(!report.contains("警告"), "{report}");
    // 测试进程自己可能带着担保开关，这里要的是机器上的实情。
    if cowwt_core::fs::holders::unlisted().near.is_empty() {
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

/// 去重被强制终止后，收尾时有这样的进程在运行：文件都换回原样，换下来的副本无法确认
/// 有没有被打开，保留下来，但不能说成文件出现了两个版本。
#[cfg(feature = "checkpoints")]
#[test]
fn a_recovery_beside_such_a_process_reports_no_conflict() {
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
    let before = snapshot(&wt);
    // 交换的时候没有这样的进程；机器上常驻的那些由开关担保。
    let mut cmd = Command::new(EXE);
    sb.env(&mut cmd, &repo);
    let points = tempfile::tempdir_in(&sb.root).unwrap();
    std::fs::write(points.path().join("compact.swapped.hold"), "").unwrap();
    let mut compact = cmd
        .env("COWWT_IGNORE_UNLISTED", "1")
        .env("COWWT_CHECKPOINT_DIR", points.path())
        .args(["compact", "--fast", wt.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let reached = points.path().join("compact.swapped.reached");
    for _ in 0..600 {
        if reached.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(reached.exists(), "没有停在交换之后");
    compact.kill().unwrap();
    compact.wait().unwrap();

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
        .env_remove("COWWT_IGNORE_UNLISTED")
        .arg("doctor")
        .output()
        .unwrap();
    drop(holder.stdin.take());
    holder.wait().unwrap();

    let report = format!("{}{}", text(&ok(&out).stdout), text(&out.stderr));
    assert!(snapshot(&wt) == before, "收尾之后内容必须完整");
    assert!(!report.contains("两个版本"), "{report}");
    assert!(report.contains("已保留"), "{report}");
    assert!(sb.state(&repo).join("recovered").exists());
    assert_eq!(sb.status(&wt), "");
}
