//! 归属与互斥：回滚、恢复和卸载只处理能证明属于自己的内容。
#![cfg(unix)]

mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::process::Output;

fn log(out: &Output) -> String {
    text(&out.stdout) + &text(&out.stderr)
}

fn registered(sb: &Sandbox, repo: &Path) -> usize {
    text(&ok(&sb.native(repo, &["worktree", "list", "--porcelain"])).stdout)
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

fn has_branch(sb: &Sandbox, repo: &Path, name: &str) -> bool {
    let name = format!("refs/heads/{name}");
    sb.native(repo, &["rev-parse", "-q", "--verify", &name])
        .status
        .success()
}

fn interrupt(run: &Paused) {
    unsafe { libc::kill(run.id() as i32, libc::SIGINT) };
}

fn doomed(sb: &Sandbox, repo: &Path, point: &str) -> Paused {
    let args = ["worktree", "add", "-b", "doomed", "../wt"];
    sb.pause_at(repo, "git", &args, point)
}

#[track_caller]
fn assert_tidy(sb: &Sandbox, repo: &Path) {
    let names = |dir: &Path| -> Vec<String> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    for dir in ["journal", "txn", "unregistered"] {
        assert_eq!(names(&sb.state(repo).join(dir)), [""; 0], "{dir}");
    }
    let left: Vec<_> = names(&sb.root)
        .into_iter()
        .filter(|n| n.starts_with(".cowwt-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// 取消期间，别人在同一个路径上新建了工作区。
#[test]
fn a_reused_path_belongs_to_its_new_owner() {
    for with_cowwt in [true, false] {
        // 对方在目录移走之前还是之后动手。
        for early in [true, false] {
            let sb = Sandbox::new();
            let repo = sb.repo("repo");
            let wt = sb.root.join("wt");
            let mut run = doomed(&sb, &repo, "add.caching");
            if early {
                ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
            } else {
                interrupt(&run);
                run = run.until("rollback.quarantined");
                assert!(!wt.exists());
            }
            let args = ["worktree", "add", "-f", "-b", "theirs", "../wt"];
            ok(&if with_cowwt {
                sb.git(&repo, &args)
            } else {
                sb.native(&repo, &args)
            });
            write(&wt.join("save"), "theirs\n");
            if early {
                interrupt(&run);
            }
            let out = run.resume();
            let said = format!("cowwt {with_cowwt} early {early}: {}", log(&out));
            assert_eq!(out.status.code(), Some(130), "{said}");
            assert_eq!(read(&wt.join("save")), "theirs\n", "{said}");
            assert_eq!(sb.status(&wt), "?? save\n", "{said}");
            assert_eq!(registered(&sb, &repo), 2, "{said}");
            assert!(has_branch(&sb, &repo, "theirs"), "{said}");
            assert_tidy(&sb, &repo);
        }
    }
}

/// 取消期间，新工作区被移到了别处：它有了新的用途，保持原样。
#[test]
fn a_moved_worktree_stays_registered() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let run = doomed(&sb, &repo, "add.caching");
    ok(&sb.native(&repo, &["worktree", "move", "../wt", "../moved"]));
    write(&sb.root.join("moved/save"), "mine\n");
    interrupt(&run);
    assert_eq!(run.resume().status.code(), Some(130));
    let moved = sb.root.join("moved");
    assert_eq!(read(&moved.join("save")), "mine\n");
    ok(&sb.native(&moved, &["reset", "-q", "--hard"]));
    assert_eq!(sb.status(&moved), "?? save\n");
    assert_eq!(registered(&sb, &repo), 2);
    assert!(has_branch(&sb, &repo, "doomed"));
    assert_tidy(&sb, &repo);
}

/// 目标里出现的任何文件都是用户的，包括空文件和与源码开头相同的文件。
#[test]
fn files_in_the_target_are_never_taken_for_half_written_ones() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    let rel = "src/m1/f1.txt";
    let original = read(&repo.join(rel));
    let same_length = "X".repeat(original.len());
    for new in ["", "file 1\n", &same_length] {
        let run = doomed(&sb, &repo, "add.caching");
        write(&wt.join(rel), new);
        interrupt(&run);
        let out = run.resume();
        assert_eq!(out.status.code(), Some(130));
        assert!(text(&out.stderr).contains("f1.txt"), "{}", log(&out));
        assert!(read(&wt.join(rel)) == new);
        assert_eq!(registered(&sb, &repo), 2);
        ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
        ok(&sb.native(&repo, &["branch", "-D", "doomed"]));
        assert_tidy(&sb, &repo);
    }
    // 没有改动时完全清理。
    let run = doomed(&sb, &repo, "add.caching");
    interrupt(&run);
    assert_eq!(run.resume().status.code(), Some(130));
    assert!(!wt.exists() && has_branch(&sb, &repo, "doomed"));
    assert_eq!(registered(&sb, &repo), 1);
}

/// 检出失败时，目标里的文件只可能是别人写的，原地保留。
#[test]
fn files_written_during_a_failed_checkout_stay_in_place() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    write(&repo.join(".gitattributes"), "bad.bin filter=bad\n");
    write(&repo.join("bad.bin"), "s\n");
    sb.commit(&repo, "bad file");
    let script = format!(
        "cd '{}' && mkdir -p src/m1 src/m2 && : > src/m1/f1.txt && echo 'file 2' > src/m2/f2.txt; false",
        wt.display()
    );
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", &script]));
    ok(&sb.native(&repo, &["config", "filter.bad.required", "true"]));
    let out = sb.git(&repo, &["worktree", "add", "-b", "doomed", "../wt"]);
    assert_eq!(out.status.code(), Some(128), "{}", log(&out));
    let said = text(&out.stderr);
    assert!(said.contains("f1.txt") && said.contains("f2.txt"), "{said}");
    assert_eq!(read(&wt.join("src/m1/f1.txt")), "");
    assert_eq!(read(&wt.join("src/m2/f2.txt")), "file 2\n");
    assert_eq!(registered(&sb, &repo), 2);
    assert_tidy(&sb, &repo);
}

#[test]
fn caches_are_installed_all_or_nothing() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    write(&repo.join("node_modules/t"), "old\n");
    write(&repo.join("target/t"), "old\n");

    // 还在准备：目标里没有任何缓存，取消后完全清理。
    let run = doomed(&sb, &repo, "add.cache-cloned");
    assert!(!wt.join("node_modules").exists() && !wt.join("target").exists());
    interrupt(&run);
    assert_eq!(run.resume().status.code(), Some(130));
    assert!(!wt.exists());
    assert_eq!(registered(&sb, &repo), 1);
    ok(&sb.native(&repo, &["branch", "-D", "doomed"]));

    // 已经装入：工作区是完整的，此时取消会保留它，别人的改动也都还在。
    for how in [Edit::InPlace, Edit::Replace] {
        let run = doomed(&sb, &repo, "add.cache-installed");
        let edited = sneak(&wt.join("node_modules/t"), how);
        interrupt(&run);
        let out = run.resume();
        assert_eq!(out.status.code(), Some(130), "{}", log(&out));
        assert_eq!(read(&wt.join("node_modules/t")), edited);
        assert_eq!(read(&wt.join("target/t")), "old\n");
        assert_eq!(sb.status(&wt), "");
        assert_eq!(registered(&sb, &repo), 2);
        assert_tidy(&sb, &repo);
        ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
        ok(&sb.native(&repo, &["branch", "-D", "doomed"]));
    }
}

/// git 允许使用已经存在的空目录；取消之后它还在，并且可以直接重试。
#[test]
fn an_empty_target_directory_can_be_used_again() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    std::fs::create_dir(&wt).unwrap();
    std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o750)).unwrap();
    let run = doomed(&sb, &repo, "add.caching");
    interrupt(&run);
    assert_eq!(run.resume().status.code(), Some(130));
    assert_eq!(std::fs::read_dir(&wt).unwrap().count(), 0);
    assert_eq!(wt.metadata().unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(registered(&sb, &repo), 1);
    ok(&sb.git(&repo, &["worktree", "add", "../wt", "doomed"]));
    assert_eq!(sb.status(&wt), "");
    let git_dir = repo.join(".git/worktrees/wt");
    assert!(!git_dir.join("cowwt-owner").exists(), "成功后不留标记");
}

/// 注销到一半被终止：已经确认的由下一个命令删掉，还没有结论的放回去。
#[test]
fn half_removed_registrations_are_settled() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    for name in ["mine", "theirs"] {
        let at = format!("../{name}");
        ok(&sb.native(&repo, &["worktree", "add", "--detach", &at]));
        let from = repo.join(".git/worktrees").join(name);
        let holder = match name {
            "mine" => "unregistered/token.doomed",
            _ => "unregistered/token",
        };
        let parked = sb.state(&repo).join(holder);
        std::fs::create_dir_all(&parked).unwrap();
        std::fs::rename(&from, parked.join(name)).unwrap();
    }
    ok(&sb.cowwt(&repo, &["recover", "list"]));
    assert!(!repo.join(".git/worktrees/mine").exists());
    assert_eq!(sb.status(&sb.root.join("theirs")), "");
    assert_tidy(&sb, &repo);
}

fn recovered(sb: &Sandbox, repo: &Path) -> PathBuf {
    sb.state(repo).join("recovered")
}

#[test]
fn unreadable_directories_are_not_lost_by_recovery() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    write(&repo.join(".gitattributes"), "bad.bin filter=bad\n");
    write(&repo.join("bad.bin"), "s\n");
    sb.commit(&repo, "bad file");
    let script = format!(
        "cd '{}' && mkdir docs && echo mine > docs/myfile && chmod 000 docs; false",
        wt.display()
    );
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", &script]));
    ok(&sb.native(&repo, &["config", "filter.bad.required", "true"]));
    let run = doomed(&sb, &repo, "rollback.quarantined");
    // 原位置被占用，整个目录只能进入保留区。
    std::fs::create_dir(&wt).unwrap();
    run.resume();
    let listed = text(&ok(&sb.cowwt(&repo, &["recover", "list"])).stdout);
    assert!(listed.contains("无法读取"), "{listed}");
    let id = listed.split_whitespace().next().unwrap().to_owned();
    let out = sb.cowwt(&repo, &["recover", "restore", &id]);
    assert!(!out.status.success(), "{}", log(&out));
    assert_eq!(std::fs::read_dir(&wt).unwrap().count(), 0, "一个文件都不动");
    let docs = recovered(&sb, &repo).join(&id).join("files/docs");
    assert!(docs.exists());
    std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(0o755)).unwrap();
    ok(&sb.cowwt(&repo, &["recover", "restore", &id]));
    assert_eq!(read(&wt.join("docs/myfile")), "mine\n");
    assert!(!recovered(&sb, &repo).join(&id).exists());
}

/// 不知道文件原来在哪里时，一个都不能动。
#[test]
fn restoring_needs_a_known_location() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    let dir = recovered(&sb, &repo).join("lost");
    let info = dir.join("info.json");
    let valid = format!("{{\"root\":{wt:?},\"keptAt\":1}}");
    write(&dir.join("files/src/save.txt"), "keep\n");
    let before = snapshot(&repo);
    let set =
        |mode| std::fs::set_permissions(&info, std::fs::Permissions::from_mode(mode)).unwrap();
    for broken in [
        "denied",
        "{",
        "{\"root\":\"\",\"keptAt\":1}",
        "{\"root\":\"wt\",\"keptAt\":1}",
    ] {
        write(&info, if broken == "denied" { &valid } else { broken });
        if broken == "denied" {
            set(0o000);
        }
        let listed = text(&ok(&sb.cowwt(&repo, &["recover", "list"])).stdout);
        assert!(listed.contains("原位置未知"), "{listed}");
        assert!(listed.contains("save.txt"), "{listed}");
        let out = sb.cowwt(&repo, &["recover", "restore", "lost"]);
        assert!(!out.status.success(), "{broken}: {}", log(&out));
        assert_eq!(read(&dir.join("files/src/save.txt")), "keep\n");
        assert!(info.exists() && snapshot(&repo) == before, "{broken}");
        set(0o644);
    }
    write(&info, &valid);
    ok(&sb.cowwt(&repo, &["recover", "restore", "lost"]));
    assert_eq!(read(&wt.join("src/save.txt")), "keep\n");
    assert!(!dir.exists());
}

/// 去重途中，暂存区里可能是唯一一份新内容。
#[cfg(target_os = "macos")]
#[test]
fn uninstall_waits_for_running_operations() {
    use std::io::Write;
    let sb = Sandbox::new();
    if !sb.supports_cow() {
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
    let out = sb.cowwt(&sb.root, &["uninstall"]);
    assert_eq!(out.status.code(), Some(1), "{}", log(&out));
    assert!(log(&out).contains("正在该仓库中运行"), "{}", log(&out));
    ok(&run.resume());
    assert!(read(&path).ends_with("the only copy\n"));
    let out = sb.cowwt(&sb.root, &["uninstall"]);
    ok(&out);
    assert!(!sb.state(&repo).exists());
    assert!(!repo.join(".git/cowwt.lock").exists());
}

/// 遗留的事务没能收尾时，卸载不能删掉它的暂存区。
#[test]
fn uninstall_keeps_what_could_not_be_settled() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    let state = sb.state(&repo);
    let stage = state.join("txn/dead");
    write(&stage.join("quarantine/data"), "the only copy\n");
    // 原位置已被占用，保留区又无法建立。
    write(&state.join("recovered"), "");
    let json = format!(
        "{{\"Begin\":{{\"stage\":{:?},\"target\":{:?}}}}}",
        stage,
        sb.root.join("wt")
    );
    let sum = xxhash_rust::xxh3::xxh3_64(json.as_bytes());
    let header = format!("{sum:016x} {json}\n");
    write(&state.join("journal/dead"), &header);
    let out = sb.cowwt(&sb.root, &["uninstall"]);
    assert_eq!(out.status.code(), Some(1), "{}", log(&out));
    assert_eq!(read(&stage.join("quarantine/data")), "the only copy\n");
    std::fs::remove_file(state.join("recovered")).unwrap();
    let out = sb.cowwt(&sb.root, &["uninstall"]);
    ok(&out);
    let kept = std::fs::read_dir(state.join("recovered")).unwrap().next();
    let kept = kept.unwrap().unwrap().path().join("files/data");
    assert_eq!(read(&kept), "the only copy\n");
}
