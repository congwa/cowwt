//! 创建期间目标工作区被别人移走、换掉或使用：只写自己创建的那个目录，别人的一切保持原样。
#![cfg(unix)]

mod common;

use common::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

/// 装入之前。
const BEFORE: [&str; 4] = ["add.scanned", "add.cloned", "add.caching", "add.installing"];
/// 源码已经开始装入。
const AFTER: [&str; 3] = ["add.installed", "add.indexing", "add.cache-installing"];

fn log(out: &Output) -> String {
    text(&out.stdout) + &text(&out.stderr)
}

fn interrupt(run: &Paused) {
    unsafe { libc::kill(run.id() as i32, libc::SIGINT) };
}

/// 带缓存、本地配置与 hook 的仓库；hook 每次执行都会记下所在目录。
fn repo(sb: &Sandbox) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/a.js"), "ours\n");
    write(&repo.join(".env"), "OURS=1\n");
    let hook = repo.join(".git/hooks/post-checkout");
    let script = format!("#!/bin/sh\npwd >> '{}'\n", hooked(sb).display());
    write(&hook, &script);
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo
}

fn hooked(sb: &Sandbox) -> PathBuf {
    sb.root.join("hook.log")
}

fn hooks_run(sb: &Sandbox) -> usize {
    std::fs::read_to_string(hooked(sb)).map_or(0, |t| t.lines().count())
}

/// 登记目录里的全部文件，连同字节内容。
fn registration(repo: &Path, name: &str) -> BTreeMap<String, (String, Vec<u8>)> {
    snapshot(&repo.join(".git/worktrees").join(name))
}

#[track_caller]
fn assert_tidy(sb: &Sandbox, repo: &Path, context: &str) {
    let mut dirs = vec![sb.root.clone(), repo.join(".worktrees")];
    for name in ["journal", "txn", "unregistered"] {
        let dir = sb.state(repo).join(name);
        assert!(
            std::fs::read_dir(&dir).map_or(true, |mut d| d.next().is_none()),
            "{context}: {name}"
        );
    }
    dirs.retain(|d| d.exists());
    for dir in dirs {
        for e in std::fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name();
            let name = name.to_string_lossy();
            assert!(!name.starts_with(".cowwt-"), "{context}: {name}");
        }
    }
}

/// 目标嵌套在主工作区里。移走之后，从原路径向上会找到主仓库，绝不能重置它。
#[test]
fn a_moved_target_never_resets_the_enclosing_repository() {
    for point in BEFORE.into_iter().chain(AFTER) {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = repo(&sb);
        write(&repo.join(".git/info/exclude"), ".worktrees/\n");
        write(&repo.join("a.txt"), "unsaved work\n");
        write(&repo.join("src/m1/f1.txt"), "staged work\n");
        ok(&sb.native(&repo, &["add", "src/m1/f1.txt"]));
        let args = ["add", "-b", "first", ".worktrees/child"];
        let run = sb.pause_at(&repo, "cowwt", &args, point);
        ok(&sb.native(&repo, &["worktree", "move", ".worktrees/child", "../moved"]));
        // 暂存区就在目标旁边，不算主工作区的内容。
        let contents = || {
            let mut all = snapshot(&repo);
            all.retain(|p, _| !p.starts_with(".worktrees"));
            all
        };
        let (files, index) = (contents(), std::fs::read(repo.join(".git/index")));
        let status = sb.status(&repo);
        let out = run.resume();
        let said = format!("{point}: {}", log(&out));
        assert!(!out.status.success(), "{said}");
        assert!(contents() == files, "{said}");
        assert_eq!(sb.status(&repo), status, "{said}");
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index.unwrap()
        );
        assert!(!repo.join(".worktrees/child").exists(), "{said}");
        assert_eq!(hooks_run(&sb), 0, "{said}");
        // 移走的工作区仍然登记着；内容装入之后才移走的，本身是完整的。
        let moved = sb.root.join("moved");
        if AFTER.contains(&point) {
            assert_eq!(sb.status(&moved), "", "{said}");
        } else {
            ok(&sb.native(&moved, &["reset", "-q", "--hard"]));
        }
        assert_eq!(
            read(&moved.join("src/m1/f1.txt")),
            text(&ok(&sb.native(&repo, &["show", "HEAD:src/m1/f1.txt"])).stdout)
        );
        assert_tidy(&sb, &repo, point);
    }
}

/// 原路径上换成了别人的第二个工作区：它的文件、索引、本地配置与登记都不能变。
#[test]
fn a_second_worktree_at_the_same_path_is_untouched() {
    for point in BEFORE.into_iter().chain(AFTER) {
        for moved in [true, false] {
            let sb = Sandbox::new();
            if !sb.supports_cow() {
                return;
            }
            let repo = repo(&sb);
            let wt = sb.root.join("wt");
            let args = ["worktree", "add", "-b", "first", "../wt"];
            let run = sb.pause_at(&repo, "git", &args, point);
            if moved {
                ok(&sb.native(&repo, &["worktree", "move", "../wt", "../moved"]));
            } else {
                // 登记名称也会被重新使用。
                ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
            }
            ok(&sb.native(&repo, &["worktree", "add", "-b", "second", "../wt"]));
            let name = if moved { "wt1" } else { "wt" };
            write(&wt.join("a.txt"), "their edit\n");
            write(&wt.join("new.txt"), "their file\n");
            write(&wt.join(".env"), "THEIRS=1\n");
            ok(&sb.native(&wt, &["add", "new.txt"]));
            let status = sb.status(&wt);
            let before = (snapshot(&wt), registration(&repo, name), hooks_run(&sb));
            let out = run.resume();
            let said = format!("{point} moved {moved}: {}", log(&out));
            assert!(!out.status.success(), "{said}");
            let after = (snapshot(&wt), registration(&repo, name), hooks_run(&sb));
            assert!(after == before, "{said}");
            assert_eq!(sb.status(&wt), status, "{said}");
            let head = text(&sb.native(&wt, &["symbolic-ref", "HEAD"]).stdout);
            assert_eq!(head.trim(), "refs/heads/second", "{said}");
            assert_tidy(&sb, &repo, point);
        }
    }
}

/// 源码装入之后，目标里的改动不会被覆盖，git status 也看得到。
#[test]
fn edits_made_while_installing_survive() {
    for point in AFTER {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = repo(&sb);
        let wt = sb.root.join("wt");
        let args = ["worktree", "add", "--detach", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, point);
        let nested = sneak(&wt.join("src/m2/f2.txt"), Edit::Replace);
        write(&wt.join("a.txt"), "edited\n");
        std::fs::remove_file(wt.join("src/m3/f3.txt")).unwrap();
        ok(&run.resume());
        assert_eq!(read(&wt.join("a.txt")), "edited\n", "{point}");
        assert_eq!(read(&wt.join("src/m2/f2.txt")), nested, "{point}");
        assert_eq!(
            sb.status(&wt),
            " M a.txt\n M src/m2/f2.txt\n D src/m3/f3.txt\n",
            "{point}"
        );
    }
}

/// 装入之前目标里已经有同名文件：保留对方的，并说明。
#[test]
fn files_already_at_a_tracked_path_are_kept() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = repo(&sb);
    let wt = sb.root.join("wt");
    let args = ["worktree", "add", "--detach", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.installing");
    write(&wt.join("a.txt"), "theirs\n");
    write(&wt.join("src/m1/f1.txt"), "theirs\n");
    // 不能穿过对方的链接写到别处。
    let elsewhere = sb.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    link(&elsewhere, &wt.join("bin"));
    let out = run.resume();
    ok(&out);
    assert!(log(&out).contains("src/m1/f1.txt 已存在"), "{}", log(&out));
    assert_eq!(read(&wt.join("a.txt")), "theirs\n");
    assert_eq!(read(&wt.join("src/m1/f1.txt")), "theirs\n");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    let status = sb.status(&wt);
    assert!(status.starts_with(" M a.txt\n"), "{status}");
    assert!(status.contains(" M src/m1/f1.txt\n"), "{status}");
    assert!(!status.contains("f2.txt"), "{status}");
}

/// 暂存过的内容可能只存在于索引里，取消时不能连索引一起删掉。
#[test]
fn staged_content_survives_cancellation() {
    for then in ["restore", "delete", "conflict", "commit"] {
        for resumed in [false, true] {
            let sb = Sandbox::new();
            let repo = repo(&sb);
            let wt = sb.root.join("wt");
            let args = ["worktree", "add", "-b", "doomed", "../wt"];
            let run = sb.pause_at(&repo, "git", &args, "add.caching");
            write(&wt.join("a.txt"), "only in the index\n");
            ok(&sb.native(&wt, &["add", "a.txt"]));
            let mut spec = ":a.txt";
            match then {
                "restore" => {
                    let args = ["restore", "--worktree", "--source=HEAD", "a.txt"];
                    ok(&sb.native(&wt, &args));
                }
                "delete" => std::fs::remove_file(wt.join("a.txt")).unwrap(),
                "conflict" => {
                    let id = text(&ok(&sb.native(&wt, &["rev-parse", ":a.txt"])).stdout);
                    let entry = format!("100644 {} 2\ta.txt\n", id.trim());
                    ok(&sb.native(&wt, &["rm", "-q", "--cached", "a.txt"]));
                    std::fs::remove_file(wt.join("a.txt")).unwrap();
                    let list = sb.root.join("entry");
                    write(&list, &entry);
                    let git = cowwt_git_shim::find_real_git().unwrap();
                    let script = format!(
                        "'{}' update-index --index-info < '{}'",
                        git.display(),
                        list.display()
                    );
                    let mut cmd = std::process::Command::new("sh");
                    sb.env(&mut cmd, &wt);
                    ok(&cmd.args(["-c", &script]).output().unwrap());
                    spec = ":2:a.txt";
                }
                _ => {
                    ok(&sb.native(&wt, &["commit", "-qm", "theirs"]));
                    std::fs::remove_file(wt.join("a.txt")).unwrap();
                    spec = "HEAD:a.txt";
                }
            }
            if !resumed {
                interrupt(&run);
            }
            let out = run.resume();
            let said = format!("{then} resumed {resumed}: {}", log(&out));
            assert!(!out.status.success(), "{said}");
            let shown = sb.native(&wt, &["show", spec]);
            assert_eq!(text(&shown.stdout), "only in the index\n", "{said}");
            let list = text(&ok(&sb.native(&repo, &["worktree", "list"])).stdout);
            assert_eq!(list.lines().count(), 2, "{said}");
            let branch = ["rev-parse", "-q", "--verify", "refs/heads/doomed"];
            ok(&sb.native(&repo, &branch));
            assert_tidy(&sb, &repo, &said);
        }
    }
}

/// 有损的 clean 过滤器会让追加了内容的文件看起来没有改动。
#[test]
fn lossy_filters_do_not_hide_edits() {
    for point in ["add.caching", "add.installing", "add.installed"] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = repo(&sb);
        write(&repo.join(".gitattributes"), "*.conf filter=strip\n");
        write(&repo.join("app.conf"), "value\n");
        ok(&sb.native(&repo, &["config", "filter.strip.smudge", "cat"]));
        ok(&sb.native(&repo, &["config", "filter.strip.clean", "sed '/^#/d'"]));
        sb.commit(&repo, "filter");
        let wt = sb.root.join("wt");
        let args = ["worktree", "add", "-b", "doomed", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, point);
        write(&wt.join("app.conf"), "value\n# my note\n");
        interrupt(&run);
        let out = run.resume();
        assert_eq!(out.status.code(), Some(130), "{point}: {}", log(&out));
        assert_eq!(
            read(&wt.join("app.conf")),
            "value\n# my note\n",
            "{point}: {}",
            log(&out)
        );
    }
}

/// 单独补齐缓存时同样只写最初的那个目录。
#[test]
fn filling_never_writes_into_a_replacement() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = repo(&sb);
    let wt = sb.root.join("wt");
    ok(&sb.native(&repo, &["worktree", "add", "-b", "first", "../wt"]));
    let args = ["hook", "cursor"];
    let run = sb.pause_at(&wt, "cowwt", &args, "add.cache-installing");
    ok(&sb.native(&repo, &["worktree", "move", "../wt", "../moved"]));
    ok(&sb.native(&repo, &["worktree", "add", "-b", "second", "../wt"]));
    let before = (snapshot(&wt), registration(&repo, "wt1"));
    let out = run.resume();
    assert!(log(&out).contains("被移走"), "{}", log(&out));
    assert!((snapshot(&wt), registration(&repo, "wt1")) == before);
    assert_tidy(&sb, &repo, "fill");
}

/// 上级目录不可写，无法建立暂存区：由 git 直接检出，结果与原生一致。
#[test]
fn checks_out_directly_without_a_staging_area() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sb = Sandbox::new();
    let repo = repo(&sb);
    let parent = sb.root.join("shared");
    let wt = parent.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    let out = sb.git(&repo, &["worktree", "add", "--detach", "../shared/wt"]);
    allow(0o755);
    ok(&out);
    assert_eq!(sb.status(&wt), "");
    assert_eq!(read(&wt.join("a.txt")), read(&repo.join("a.txt")));
    assert_eq!(hooks_run(&sb), 1);
    assert_tidy(&sb, &repo, "direct");
}

/// 装入之后索引里的状态与磁盘完全一致，第一次 git status 不必重新读取文件。
#[test]
fn the_new_index_is_up_to_date() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = repo(&sb);
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    let wt = sb.root.join("wt");
    // 不带刷新的比较：状态对不上的条目都会列出来。
    let stale = sb.native(&wt, &["diff-files", "--name-only"]);
    assert_eq!(text(&ok(&stale).stdout), "");
}
