//! 创建期间，别人同时在新工作区或仓库里做 git 操作：他们的提交、暂存、配置与文件都不能受影响。
#![cfg(unix)]

mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn log(out: &Output) -> String {
    text(&out.stdout) + &text(&out.stderr)
}

fn rev(sb: &Sandbox, dir: &Path, name: &str) -> String {
    let out = sb.native(dir, &["rev-parse", "-q", "--verify", name]);
    text(&out.stdout).trim().to_owned()
}

fn said(sb: &Sandbox, dir: &Path, args: &[&str]) -> String {
    text(&ok(&sb.native(dir, args)).stdout)
}

fn registered(sb: &Sandbox, repo: &Path) -> usize {
    said(sb, repo, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < limit, "没有等到 {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 用仓库里的脚本让 git 停在某一步，不依赖 cowwt 的内部细节。
struct Gate {
    hold: PathBuf,
    ready: PathBuf,
}

impl Gate {
    fn new(sb: &Sandbox, name: &str) -> Self {
        let gate = Self {
            hold: sb.root.join(format!("{name}.hold")),
            ready: sb.root.join(format!("{name}.ready")),
        };
        write(&gate.hold, "");
        gate
    }

    /// 第一次执行到这里时停住，放行之后不再停留。
    fn script(&self) -> String {
        format!(
            "touch '{0}'; while test -f '{1}'; do sleep .01; done",
            self.ready.display(),
            self.hold.display()
        )
    }

    fn wait(&self) {
        wait_for("暂停点", || self.ready.exists());
    }

    fn open(&self) {
        std::fs::remove_file(&self.hold).unwrap();
    }
}

fn spawn(sb: &Sandbox, dir: &Path, args: &[&str]) -> Child {
    let mut cmd = Command::new(sb.shims().join("git"));
    sb.env(&mut cmd, dir);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn interrupt(id: u32) {
    unsafe { libc::kill(id as i32, libc::SIGINT) };
}

/// 有两个提交，并且检出时会停在过滤器里的仓库。
fn slow_repo(sb: &Sandbox) -> (PathBuf, Gate) {
    let repo = sb.repo("repo");
    write(&repo.join(".gitattributes"), "slow.bin filter=slow\n");
    write(&repo.join("slow.bin"), "slow\n");
    sb.commit(&repo, "slow file");
    let gate = Gate::new(sb, "smudge");
    let smudge = format!("{}; cat", gate.script());
    ok(&sb.native(&repo, &["config", "filter.slow.smudge", &smudge]));
    (repo, gate)
}

/// 停在 git 写好登记、cowwt 还没有认定归属的时刻。
fn stop_while_registering(sb: &Sandbox, repo: &Path, wt: &Path) -> Gate {
    use std::os::unix::fs::PermissionsExt;
    let gate = Gate::new(sb, "register");
    let hook = repo.join(".git/hooks/reference-transaction");
    write(
        &hook,
        &format!(
            "#!/bin/sh\ncat >/dev/null\nif test \"$1\" = committed && test -f '{}/.git' && test -f '{}'; then {}; fi\n",
            wt.display(),
            gate.hold.display(),
            gate.script()
        ),
    );
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    gate
}

#[test]
fn commits_made_during_checkout_stay_on_their_branch() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    let wt = sb.root.join("wt");
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    write(&wt.join("y"), "mine");
    ok(&sb.native(&wt, &["add", "y"]));
    ok(&sb.native(&wt, &["commit", "-qm", "mine"]));
    let mine = rev(&sb, &wt, "HEAD");
    let reflog = said(&sb, &wt, &["reflog"]);
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(128), "{}", log(&out));
    assert_eq!(rev(&sb, &repo, "refs/heads/first"), mine);
    assert_eq!(rev(&sb, &wt, "HEAD"), mine);
    assert_eq!(said(&sb, &wt, &["reflog"]), reflog);
    assert_eq!(said(&sb, &wt, &["show", ":y"]), "mine");
    assert_eq!(read(&wt.join("y")), "mine");
}

#[test]
fn a_worktree_created_at_the_same_path_keeps_its_commits() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    let wt = sb.root.join("wt");
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
    let add = ["worktree", "add", "--no-checkout", "-b", "second", "../wt"];
    ok(&sb.native(&repo, &add));
    write(&wt.join("y"), "mine");
    ok(&sb.native(&wt, &["add", "y"]));
    ok(&sb.native(&wt, &["commit", "-qm", "mine"]));
    let mine = rev(&sb, &wt, "HEAD");
    let reflog = said(&sb, &wt, &["reflog"]);
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert!(!out.status.success(), "{}", log(&out));
    assert_eq!(rev(&sb, &repo, "refs/heads/second"), mine);
    assert_eq!(said(&sb, &wt, &["reflog"]), reflog);
    assert_eq!(sb.status(&wt), "");
    assert!(!wt.join("a.txt").exists(), "没有往别人的工作区里写");
}

/// 分支被移到别的提交上，`HEAD` 文件本身不变。
#[test]
fn moving_the_branch_during_creation_is_noticed() {
    for point in ["add.installing", "add.indexing"] {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        write(&repo.join("second.txt"), "second\n");
        sb.commit(&repo, "second");
        let wt = sb.root.join("wt");
        let ran = sb.root.join("hook-ran");
        write(
            &repo.join(".git/hooks/post-checkout"),
            &format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );
        let hook = repo.join(".git/hooks/post-checkout");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(hook, mode).unwrap();
        let args = ["worktree", "add", "-b", "first", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, point);
        ok(&sb.native(&wt, &["update-ref", "HEAD", "HEAD~1"]));
        let out = run.resume();
        let said = format!("{point}: {}", log(&out));
        assert!(!out.status.success(), "{said}");
        assert_eq!(
            rev(&sb, &repo, "refs/heads/first"),
            rev(&sb, &repo, "main~1"),
            "{said}"
        );
        assert!(!ran.exists(), "{said}");
        assert_eq!(registered(&sb, &repo), 2, "{said}");
    }
}

#[test]
fn content_staged_before_the_claim_is_kept() {
    // 另外两种是合并冲突留下的索引，以及无法解析的索引。
    for kind in ["staged", "conflict", "unknown"] {
        for cancel in [false, true] {
            let sb = Sandbox::new();
            let (repo, slow) = slow_repo(&sb);
            slow.open();
            let wt = sb.root.join("wt");
            let gate = stop_while_registering(&sb, &repo, &wt);
            let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
            gate.wait();
            write(&wt.join("a.txt"), "staged\n");
            let blob = said(&sb, &wt, &["hash-object", "-w", "a.txt"]);
            std::fs::remove_file(wt.join("a.txt")).unwrap();
            let index = repo.join(".git/worktrees/wt/index");
            match kind {
                "staged" => {
                    let info = format!("100644,{},a.txt", blob.trim());
                    ok(&sb.native(&wt, &["update-index", "--add", "--cacheinfo", &info]));
                }
                "conflict" => {
                    let base = rev(&sb, &repo, "HEAD");
                    let merge = ["read-tree", "-m", "-i", "--aggressive"];
                    let tree = |content: &str| {
                        write(&sb.root.join("blob"), content);
                        let blob = sb.root.join("blob");
                        let blob = said(
                            &sb,
                            &repo,
                            &["hash-object", "-w", "--no-filters", blob.to_str().unwrap()],
                        );
                        let line = format!("100644 blob {}\ta.txt\n", blob.trim());
                        let file = sb.root.join("tree");
                        write(&file, &line);
                        let script = format!("git mktree < '{}'", file.display());
                        let mut cmd = Command::new("sh");
                        sb.env(&mut cmd, &repo);
                        cmd.env("COWWT_BYPASS", "1").args(["-c", &script]);
                        text(&ok(&cmd.output().unwrap()).stdout).trim().to_owned()
                    };
                    let (ours, theirs) = (tree("staged\n"), tree("theirs\n"));
                    let mut args = merge.to_vec();
                    args.extend([base.as_str(), &ours, &theirs]);
                    ok(&sb.native(&wt, &args));
                    assert!(!said(&sb, &wt, &["ls-files", "-u"]).is_empty());
                }
                _ => write(&index, "not an index"),
            }
            let before = std::fs::read(&index).unwrap();
            if cancel {
                interrupt(run.id());
            }
            gate.open();
            let out = run.wait_with_output().unwrap();
            let context = format!("{kind} {cancel}: {}", log(&out));
            assert!(!out.status.success(), "{context}");
            assert!(index.exists(), "{context}");
            assert!(std::fs::read(&index).unwrap() == before, "{context}");
            assert_eq!(rev(&sb, &repo, "refs/heads/first"), rev(&sb, &repo, "main"));
        }
    }
}

#[test]
fn worktree_settings_changed_during_creation_are_kept() {
    for early in [true, false] {
        let sb = Sandbox::new();
        let (repo, slow) = slow_repo(&sb);
        ok(&sb.native(&repo, &["config", "extensions.worktreeConfig", "true"]));
        ok(&sb.native(&repo, &["config", "--worktree", "review.value", "main"]));
        let wt = sb.root.join("wt");
        let gate = stop_while_registering(&sb, &repo, &wt);
        if !early {
            gate.open();
        }
        let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
        if early {
            gate.wait();
        } else {
            slow.wait();
        }
        ok(&sb.native(&wt, &["config", "--worktree", "review.value", "user"]));
        if early {
            gate.open();
            slow.wait();
        }
        interrupt(run.id());
        slow.open();
        let out = run.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(130), "{}", log(&out));
        assert!(wt.exists(), "{early}: {}", log(&out));
        assert_eq!(
            said(&sb, &wt, &["config", "--worktree", "review.value"]),
            "user\n"
        );
    }
}

/// 只是继承了配置、没有人改过时，照常创建与撤销。
#[test]
fn inherited_worktree_settings_are_not_mistaken_for_changes() {
    let sb = Sandbox::new();
    let (repo, slow) = slow_repo(&sb);
    ok(&sb.native(&repo, &["config", "extensions.worktreeConfig", "true"]));
    for (key, value) in [("core.bare", "false"), ("review.value", "main")] {
        ok(&sb.native(&repo, &["config", "--worktree", key, value]));
    }
    let root = repo.to_str().unwrap();
    ok(&sb.native(&repo, &["config", "--worktree", "core.worktree", root]));
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    slow.wait();
    interrupt(run.id());
    slow.open();
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", log(&out));
    assert!(!sb.root.join("wt").exists(), "{}", log(&out));
    ok(&sb.git(&repo, &["worktree", "add", "../wt", "first"]));
    assert_eq!(sb.status(&sb.root.join("wt")), "");
}

#[test]
fn branches_created_by_others_survive_a_cancelled_creation() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    let state = sb.state(&repo);
    std::fs::create_dir_all(&state).unwrap();
    let lock = std::fs::File::create(state.join("worktrees.lock")).unwrap();
    lock.lock().unwrap();
    let trace = sb.root.join("trace");
    let mut cmd = Command::new(sb.shims().join("git"));
    sb.env(&mut cmd, &repo);
    let run = cmd
        .args(["worktree", "add", "../wt"])
        .env("GIT_TRACE", &trace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 等它查看过分支，或者已经停在锁上。
    let asked = || std::fs::read_to_string(&trace).is_ok_and(|t| t.contains("refs/heads/wt"));
    let limit = Instant::now() + Duration::from_secs(1);
    while !asked() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(5));
    }
    let tree = rev(&sb, &repo, "HEAD^{tree}");
    let commit = ["commit-tree", &tree, "-p", "HEAD", "-m", "theirs"];
    let theirs = said(&sb, &repo, &commit).trim().to_owned();
    ok(&sb.native(&repo, &["branch", "wt", &theirs]));
    drop(lock);
    gate.wait();
    interrupt(run.id());
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", log(&out));
    assert_eq!(rev(&sb, &repo, "refs/heads/wt"), theirs, "{}", log(&out));
    assert_eq!(registered(&sb, &repo), 1);
}

/// 是否带入以目标里实际的规则文件为准，它可能已是用户自己的那一份。
#[test]
fn ignore_rules_written_during_creation_are_respected() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    let wt = sb.root.join("wt");
    write(&repo.join("pkg/keep.txt"), "keep\n");
    write(&repo.join("lib/keep.txt"), "keep\n");
    sb.commit(&repo, "packages");
    write(&repo.join(".env"), "DEMO=yes\n");
    for dir in ["pkg", "lib", "."] {
        write(&repo.join(dir).join("node_modules/index.js"), "x\n");
        write(&repo.join(dir).join("node_modules/.env"), "DEMO=yes\n");
    }
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    write(
        &wt.join(".gitignore"),
        "/pkg/node_modules/\n/lib/node_modules/\n/node_modules/*\n!/node_modules/.env\n",
    );
    write(&wt.join("pkg/.gitignore"), "!node_modules/\n");
    gate.open();
    let out = run.wait_with_output().unwrap();
    ok(&out);
    let status = said(&sb, &wt, &["status", "--porcelain", "-uall"]);
    assert_eq!(
        status,
        " M .gitignore\n?? pkg/.gitignore\n",
        "{}",
        log(&out)
    );
    assert!(!wt.join(".env").exists());
    assert!(!wt.join("pkg/node_modules").exists());
    assert!(!wt.join("node_modules").exists());
    assert_eq!(wt.join("lib/node_modules/.env").exists(), sb.supports_cow());
}

#[test]
fn exceptions_inside_ignored_directories_are_not_brought_along() {
    for pattern in ["node_modules/*", "node_modules/**", "/node_modules/**/*"] {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        let rules = format!("{pattern}\n!node_modules/.env\n");
        write(&repo.join(".gitignore"), &rules);
        sb.commit(&repo, "rules");
        write(&repo.join("node_modules/.env"), "DEMO=yes\n");
        write(&repo.join("node_modules/a/index.js"), "x\n");
        let out = sb.git(&repo, &["worktree", "add", "--detach", "../wt"]);
        ok(&out);
        let wt = sb.root.join("wt");
        assert_eq!(sb.status(&wt), "", "{pattern}: {}", log(&out));
        assert!(!wt.join("node_modules/.env").exists(), "{pattern}");
        let brought = wt.join("node_modules/a/index.js").exists();
        assert_eq!(brought, sb.supports_cow(), "{pattern}: {}", log(&out));
    }
}

/// 目录还是原来那个，里面的 `.git` 却已属于另一个仓库。
#[test]
fn a_directory_turned_into_another_repository_is_left_alone() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    write(&repo.join(".env"), "DEMO=yes\n");
    let wt = sb.root.join("wt");
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    std::fs::rename(wt.join(".git"), wt.join("old-pointer")).unwrap();
    ok(&sb.native(&wt, &["init", "-q"]));
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert!(!out.status.success(), "{}", log(&out));
    assert!(!wt.join("a.txt").exists() && !wt.join(".env").exists());
    assert!(wt.join(".git/HEAD").exists() && wt.join("old-pointer").exists());
    assert_eq!(sb.status(&wt), "?? old-pointer\n");
}

/// 上级目录不可写时由 git 直接检出，已经在那里的文件同样不会被覆盖。
#[test]
fn a_direct_checkout_does_not_overwrite_existing_files() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let parent = sb.root.join("parent");
    let wt = parent.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let set = |mode| {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let gate = stop_while_registering(&sb, &repo, &wt);
    set(0o555);
    let run = spawn(
        &sb,
        &repo,
        &["worktree", "add", "-b", "first", "../parent/wt"],
    );
    gate.wait();
    write(&wt.join("a.txt"), "mine\n");
    gate.open();
    let out = run.wait_with_output().unwrap();
    let kept = read(&wt.join("a.txt"));
    // 没有冲突时照常完成。
    let args = ["worktree", "add", "--detach", "../parent/other"];
    set(0o755);
    std::fs::create_dir(parent.join("other")).unwrap();
    set(0o555);
    let other = sb.git(&repo, &args);
    set(0o755);
    assert!(!out.status.success(), "{}", log(&out));
    assert_eq!(kept, "mine\n", "{}", log(&out));
    ok(&other);
    assert_eq!(sb.status(&parent.join("other")), "");
}

/// 指针文件使用相对路径时，归属判断同样有效。
#[test]
fn relative_pointers_are_supported() {
    let sb = Sandbox::new();
    let (repo, gate) = slow_repo(&sb);
    ok(&sb.native(&repo, &["config", "worktree.useRelativePaths", "true"]));
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    interrupt(run.id());
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", log(&out));
    assert!(!sb.root.join("wt").exists(), "{}", log(&out));
    assert_eq!(registered(&sb, &repo), 1);
    ok(&sb.git(&repo, &["worktree", "add", "../wt", "first"]));
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../native"]));
    let pointer = |name: &str| read(&sb.root.join(name).join(".git"));
    assert_eq!(pointer("wt"), pointer("native").replace("native", "wt"));
    assert_eq!(sb.status(&sb.root.join("wt")), "");
}

#[test]
fn reftable_repositories() {
    let sb = Sandbox::new();
    let repo = sb.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let init = ["init", "-q", "--ref-format=reftable"];
    if !sb.native(&repo, &init).status.success() {
        return;
    }
    write(&repo.join("a.txt"), "alpha\n");
    sb.commit(&repo, "init");
    let native = sb.native(&repo, &["worktree", "add", "-b", "n", "../n"]);
    let out = sb.git(&repo, &["worktree", "add", "-b", "w", "../w"]);
    assert_eq!(text(&ok(&out).stdout), text(&ok(&native).stdout));
    assert_eq!(sb.status(&sb.root.join("w")), "");

    let args = ["worktree", "add", "-b", "first", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.installing");
    let wt = sb.root.join("wt");
    ok(&sb.native(&wt, &["commit", "-q", "--allow-empty", "-m", "mine"]));
    let mine = rev(&sb, &wt, "HEAD");
    let out = run.resume();
    assert_eq!(out.status.code(), Some(128), "{}", log(&out));
    assert_eq!(rev(&sb, &repo, "refs/heads/first"), mine);
}

/// 被终止的工作区已经移走、原来的路径归了别人时，提示不能指向别人的工作区。
#[test]
fn advice_after_a_crash_names_the_right_worktree() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let args = ["worktree", "add", "-b", "first", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.caching");
    ok(&sb.native(&repo, &["worktree", "move", "../wt", "../moved"]));
    ok(&sb.native(&repo, &["worktree", "add", "-b", "second", "../wt"]));
    let wt = sb.root.join("wt");
    write(&wt.join("a.txt"), "user edit\n");
    run.kill();
    let out = sb.cowwt(&repo, &["recover", "list"]);
    let said = log(ok(&out));
    let moved = sb.root.join("moved");
    assert!(said.contains(moved.to_str().unwrap()), "{said}");
    assert!(!said.contains(&format!("{} ", wt.display())), "{said}");
    assert!(!said.contains("--hard"), "{said}");
    assert_eq!(read(&wt.join("a.txt")), "user edit\n");
    // 按提示补齐真正没有创建完的那一个。
    ok(&sb.native(&moved, &["reset", "-q"]));
    ok(&sb.native(&moved, &["checkout-index", "-a", "-q"]));
    assert_eq!(sb.status(&moved), "");
}

/// 日志损坏或缺了一截时，暂存区里可能是唯一一份内容，不能据此清理。
#[cfg(target_os = "macos")]
#[test]
fn a_damaged_journal_never_costs_the_only_copy() {
    use std::io::Write;
    // 依次为：完整记录损坏、丢掉最后一条记录、最后一条记录残缺。
    for damage in ["altered", "dropped", "torn", "header"] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
        settle();
        let path = sb.root.join("wt/src/m1/f1.txt");
        let mut old = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let args = ["compact", "--fast", "--all"];
        let run = sb.pause_at(&repo, "cowwt", &args, "compact.swapped");
        old.write_all(b"the only copy\n").unwrap();
        drop(old);
        run.kill();
        let state = sb.state(&repo);
        let only = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        };
        let (journal, stage) = (only(&state.join("journal")), only(&state.join("txn")));
        let intact = std::fs::read_to_string(&journal).unwrap();
        let at = intact.trim_end().rfind('\n').unwrap() + 1;
        assert!(intact[at..].contains("Swapping"), "{intact}");
        let damaged = match damage {
            "altered" => intact.replace("Swapping", "Swappinx"),
            "dropped" => intact[..at].to_owned(),
            "torn" => intact[..intact.len() - 9].to_owned(),
            _ => intact.replace("Begin", "Begim"),
        };
        std::fs::write(&journal, damaged).unwrap();
        for _ in 0..2 {
            let out = sb.cowwt(&repo, &["recover", "list"]);
            let said = log(ok(&out));
            assert!(said.contains("没能收尾"), "{damage}: {said}");
            assert!(!said.contains("没有保留的文件"), "{damage}: {said}");
            assert!(said.contains(journal.to_str().unwrap()), "{damage}: {said}");
            if damage != "header" {
                assert!(said.contains(stage.to_str().unwrap()), "{damage}: {said}");
            }
        }
        assert_eq!(sb.cowwt(&sb.root, &["uninstall"]).status.code(), Some(1));
        let kept = std::fs::read_dir(&stage)
            .unwrap()
            .filter_map(|e| std::fs::read(e.unwrap().path()).ok())
            .any(|data| data.ends_with(b"the only copy\n"));
        assert!(kept, "{damage}");
        // 日志恢复之后照常收尾，内容回到工作区。
        std::fs::write(&journal, &intact).unwrap();
        ok(&sb.cowwt(&repo, &["recover", "list"]));
        assert!(read(&path).ends_with("the only copy\n"), "{damage}");
        assert!(!journal.exists() && !stage.exists(), "{damage}");
    }
}

/// 上级目录换成了链接或文件时，放回的内容仍留在工作区里面。
#[test]
fn restoring_never_leaves_the_worktree() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    let outside = sb.root.join("outside");
    write(&outside.join("sub/note"), "theirs\n");
    std::os::unix::fs::symlink(&outside, wt.join("docs")).unwrap();
    let before = snapshot(&outside);
    // 依次为：上级是链接、更上一级是链接、上级是文件、上级不存在。
    for (i, rel) in ["docs/new", "docs/sub/new", "a.txt/new", "fresh/deep/new"]
        .into_iter()
        .enumerate()
    {
        let id = format!("kept{i}");
        let kept = sb.state(&repo).join("recovered").join(&id);
        let info = format!("{{\"root\":{wt:?},\"keptAt\":1}}");
        write(&kept.join("info.json"), &info);
        write(&kept.join("files").join(rel), rel);
        let out = sb.cowwt(&repo, &["recover", "restore", &id]);
        assert!(snapshot(&outside) == before, "{rel}: {}", log(&out));
        let at = text(&ok(&out).stdout);
        let at = Path::new(at.trim());
        assert!(at.starts_with(&wt), "{rel}: {}", at.display());
        assert_eq!(read(at), rel);
        assert!(!kept.exists(), "{rel}");
    }
    assert_eq!(read(&wt.join("a.txt")), "alpha\n");
}
