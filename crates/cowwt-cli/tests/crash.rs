//! 在每个暂停点强制终止 cowwt，再次运行后不能丢失内容，也不能留下残余。

mod common;

use common::*;
use std::path::Path;

/// 目录里除了 `known` 以外的条目。
fn strangers(dir: &Path, known: &[&str]) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !known.contains(&n.as_str()))
        .collect()
}

#[track_caller]
fn assert_tidy(sb: &Sandbox, repo: &Path, context: &str) {
    let state = sb.state(repo);
    for dir in ["journal", "txn"] {
        let left = strangers(&state.join(dir), &[]);
        assert!(left.is_empty(), "{context}: {dir} {left:?}");
    }
    let left: Vec<String> = strangers(&sb.root, &[])
        .into_iter()
        .filter(|n| n.starts_with(".cowwt-"))
        .collect();
    assert!(left.is_empty(), "{context}: {left:?}");
}

#[test]
fn killed_while_creating() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/a/index.js"), "a\n");
    write(&repo.join(".env"), "A=1\n");
    let before = snapshot(&repo);
    for (i, point) in [
        "add.scanned",
        "add.cloned",
        "add.locking",
        "add.installing",
        "add.installed",
        "add.indexing",
        "add.caching",
        "add.cache-cloned",
        "add.cache-installing",
        "add.cache-installed",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("../wt{i}");
        let args = ["worktree", "add", "--detach", &name];
        sb.pause_at(&repo, "git", &args, point).kill();
        let wt = sb.root.join(&name[3..]);
        // 下一个命令负责收尾，并说明这个工作区可能不完整。
        let next = format!("../next{i}");
        let out = sb.git(&repo, &["worktree", "add", "--detach", &next]);
        let said = text(&ok(&out).stderr);
        let usable = point.starts_with("add.cache-install");
        let git_dir = repo.join(format!(".git/worktrees/wt{i}"));
        for left in ["index.lock", "cowwt-lock", "cowwt-index", "cowwt-owner"] {
            assert!(!git_dir.join(left).exists(), "{point}: {left}");
        }
        assert_eq!(said.contains("被强制终止"), !usable, "{point}: {said}");
        assert_tidy(&sb, &repo, point);
        assert_eq!(sb.status(&sb.root.join(&next[3..])), "", "{point}");
        if !usable {
            // 按提示补齐之后与正常创建的一致。
            if said.contains("checkout-index") {
                ok(&sb.native(&wt, &["reset", "-q"]));
                ok(&sb.native(&wt, &["checkout-index", "-a", "-q"]));
            }
        }
        assert_eq!(sb.status(&wt), "", "{point}");
        assert_eq!(
            read(&wt.join("src/m1/f1.txt")),
            read(&repo.join("src/m1/f1.txt"))
        );
        assert!(snapshot(&repo) == before, "{point}: 源被改动");
    }
}

#[cfg(unix)]
#[test]
fn killed_while_rolling_back() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".gitattributes"), "bad.bin filter=bad\n");
    write(&repo.join("bad.bin"), "s\n");
    sb.commit(&repo, "bad file");
    let wt = sb.root.join("wt");
    let script = format!("echo keep > '{}/mine.txt'; false", wt.display());
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", &script]));
    ok(&sb.native(&repo, &["config", "filter.bad.required", "true"]));
    let args = ["worktree", "add", "--detach", "../wt"];
    sb.pause_at(&repo, "git", &args, "rollback.quarantined")
        .kill();
    assert!(!wt.exists(), "此刻目录在暂存区里");
    let out = text(&ok(&sb.cowwt(&repo, &["doctor"])).stdout);
    assert!(out.contains("已收尾 1 个"), "{out}");
    assert_eq!(read(&wt.join("mine.txt")), "keep\n");
    assert_tidy(&sb, &repo, "rollback");
}

#[test]
fn killed_while_compacting() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let points: &[&str] = if cfg!(target_os = "macos") {
        &[
            "compact.compared",
            "compact.swapped",
            "compact.judging",
            "compact.settled",
        ]
    } else {
        &["compact.compared"]
    };
    for (i, point) in points.iter().enumerate() {
        let name = format!("../wt{i}");
        ok(&sb.native(&repo, &["worktree", "add", "--detach", &name]));
        let wt = sb.root.join(&name[3..]);
        write(&wt.join("src/m2/f2.txt"), "edited\n");
        settle();
        let (before, other) = (snapshot(&wt), snapshot(&repo));
        let times = |root: &Path| {
            let path = root.join("src/m1/f1.txt");
            path.metadata().unwrap().modified().unwrap()
        };
        let mtime = times(&wt);
        let args = ["compact", "--fast", wt.to_str().unwrap()];
        sb.pause_at(&repo, "cowwt", &args, point).kill();
        assert!(snapshot(&wt) == before, "{point}: 终止之后内容必须完整");
        ok(&sb.cowwt(&repo, &["doctor"]));
        assert_tidy(&sb, &repo, point);
        assert!(snapshot(&wt) == before, "{point}: 收尾之后");
        assert!(snapshot(&repo) == other, "{point}: 参考工作区");
        assert_eq!(times(&wt), mtime);
        assert!(!sb.state(&repo).join("recovered").exists(), "{point}");
        assert_eq!(sb.status(&wt), " M src/m2/f2.txt\n", "{point}");
        // 再次运行可以正常完成。
        ok(&sb.cowwt(&repo, &["compact", wt.to_str().unwrap()]));
        let out = sb.cowwt(&repo, &["compact", wt.to_str().unwrap()]);
        let said = text(&ok(&out).stdout);
        assert!(said.contains("新共享 0 个文件"), "{point}: {said}");
        assert!(said.contains("原已共享 39 个"), "{point}: {said}");
    }
}

#[cfg(unix)]
fn allow(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// 暂存区里可能是唯一的一份内容。读不到它时什么都不能删，修好权限之后还能取回。
#[cfg(target_os = "macos")]
#[test]
fn an_unreadable_stage_is_never_discarded() {
    use std::io::Write;
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let wt = sb.root.join("wt");
    let path = wt.join("src/m1/f1.txt");
    let mut old = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    let run = sb.pause_at(&repo, "cowwt", &args, "compact.swapped");
    old.write_all(b"the only copy\n").unwrap();
    drop(old);
    run.kill();
    let txn = sb.state(&repo).join("txn");
    let stage = txn.join(&strangers(&txn, &[])[0]);
    allow(&stage, 0o000);
    for _ in 0..2 {
        let out = ok(&sb.cowwt(&repo, &["recover", "list"])).clone();
        let said = text(&out.stdout) + &text(&out.stderr);
        assert!(said.contains("没能收尾"), "{said}");
        assert!(!said.contains("没有保留的文件"), "{said}");
        use std::os::unix::fs::PermissionsExt;
        let mode = stage.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0, "不能自行放宽权限");
    }
    let out = sb.cowwt(&sb.root, &["uninstall"]);
    assert_eq!(out.status.code(), Some(1));
    allow(&stage, 0o755);
    ok(&sb.cowwt(&repo, &["recover", "list"]));
    assert!(read(&path).ends_with("the only copy\n"));
    assert_tidy(&sb, &repo, "unreadable stage");
}

#[cfg(unix)]
#[test]
fn an_unreadable_quarantine_is_never_discarded() {
    let sb = Sandbox::new();
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    let args = ["worktree", "add", "--detach", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.caching");
    write(&wt.join("mine.txt"), "keep\n");
    unsafe { libc::kill(run.id() as i32, libc::SIGINT) };
    run.until("rollback.quarantined").kill();
    let name = strangers(&sb.root, &[])
        .into_iter()
        .find(|n| n.starts_with(".cowwt-") && !n.ends_with("-tree"))
        .unwrap();
    let stage = sb.root.join(name);
    allow(&stage, 0o000);
    let out = ok(&sb.cowwt(&repo, &["recover", "list"])).clone();
    let said = text(&out.stdout) + &text(&out.stderr);
    assert!(said.contains("没能收尾"), "{said}");
    allow(&stage, 0o755);
    ok(&sb.cowwt(&repo, &["recover", "list"]));
    assert_eq!(read(&wt.join("mine.txt")), "keep\n");
    assert_tidy(&sb, &repo, "unreadable quarantine");
}

/// 日志是找到暂存区的唯一线索，读不懂也不能删除。
#[test]
fn a_damaged_journal_is_reported_and_kept() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    let journal = sb.state(&repo).join("journal/dead");
    write(&journal, "{\"Beg");
    let out = ok(&sb.cowwt(&repo, &["recover", "list"])).clone();
    assert!(text(&out.stderr).contains(".cowwt-dead"));
    assert_eq!(read(&journal), "{\"Beg");
    assert_eq!(
        sb.cowwt(&sb.root, &["uninstall"]).status.code(),
        Some(1),
        "还有没收尾的操作"
    );
}

/// 交换之后被终止，期间用户又改动了文件：两种改动都不能丢。
#[cfg(target_os = "macos")]
#[test]
fn edits_made_after_a_crash_survive_the_recovery() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let wt = sb.root.join("wt");
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    sb.pause_at(&repo, "cowwt", &args, "compact.swapped").kill();
    let saved = sneak(&wt.join("src/m1/f1.txt"), Edit::Replace);
    let written = sneak(&wt.join("src/m2/f2.txt"), Edit::InPlace);
    std::fs::remove_file(wt.join("src/m3/f3.txt")).unwrap();
    ok(&sb.cowwt(&repo, &["doctor"]));
    assert_eq!(read(&wt.join("src/m1/f1.txt")), saved);
    assert_eq!(read(&wt.join("src/m2/f2.txt")), written);
    assert!(!wt.join("src/m3/f3.txt").exists());
    assert_tidy(&sb, &repo, "recovery");
}
