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

fn executable(path: &Path, script: &str) {
    write(path, script);
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(path, mode).unwrap();
}

/// 有两个提交，并且检出时会停在过滤器里的仓库。
fn repo_with_slow_filter(sb: &Sandbox, driver: &str, smudge: &str) -> PathBuf {
    let repo = sb.repo("repo");
    write(
        &repo.join(".gitattributes"),
        &format!("slow.bin filter={driver}\n"),
    );
    write(&repo.join("slow.bin"), "slow\n");
    sb.commit(&repo, "slow file");
    let key = format!("filter.{driver}.smudge");
    ok(&sb.native(&repo, &["config", &key, smudge]));
    repo
}

/// 停在私有目录里准备源码的阶段：目标还是空的，索引也没有被占用。用替身代替 Git LFS，
/// 它是唯一不在目标目录里执行的过滤器。
fn slow_repo(sb: &Sandbox) -> (PathBuf, Gate) {
    let gate = Gate::new(sb, "smudge");
    executable(
        &sb.shims().join("git-lfs"),
        &format!("#!/bin/sh\n{}\nexec cat\n", gate.script()),
    );
    let repo = repo_with_slow_filter(sb, "lfs", "git-lfs smudge -- %f");
    (repo, gate)
}

/// 停在自定义过滤器里：排在前面的文件已经在目标里，索引被占用。
fn custom_repo(sb: &Sandbox) -> (PathBuf, Gate) {
    let gate = Gate::new(sb, "smudge");
    let smudge = format!("{}; cat", gate.script());
    (repo_with_slow_filter(sb, "slow", &smudge), gate)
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

/// 停在交换之后强制终止，并让暂存区里留下某个文件唯一的一份内容。返回那个文件、日志与暂存区。
#[cfg(target_os = "macos")]
fn leave_the_only_copy_staged(sb: &Sandbox, repo: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use std::io::Write;
    ok(&sb.native(repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let path = sb.root.join("wt/src/m1/f1.txt");
    let args = ["compact", "--fast", "--all"];
    // 交换之前已经打开的文件不会被换走，因此在检查之后才打开。
    let run = sb.pause_at(repo, "cowwt", &args, "compact.checked");
    let mut old = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let run = run.until("compact.swapped");
    old.write_all(b"the only copy\n").unwrap();
    drop(old);
    run.kill();
    let state = sb.state(repo);
    let only = |dir: &Path| {
        let mut entries = std::fs::read_dir(dir).unwrap();
        entries.next().unwrap().unwrap().path()
    };
    let (journal, stage) = (only(&state.join("journal")), only(&state.join("txn")));
    (path, journal, stage)
}

/// 任何一处读不到都说明不了没有内容：不清理，说明原因，修好权限之后照常收尾。
#[cfg(target_os = "macos")]
#[test]
fn unreadable_state_never_costs_the_only_copy() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    // 标记读不到时，日志可能同时丢了最后一条记录。
    for (what, dropped) in [
        ("marker", false),
        ("marker", true),
        ("stage", false),
        ("stage", true),
        ("journal", false),
        ("journals", false),
    ] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        let (path, journal, stage) = leave_the_only_copy_staged(&sb, &repo);
        let intact = std::fs::read_to_string(&journal).unwrap();
        if dropped {
            let at = intact.trim_end().rfind('\n').unwrap() + 1;
            std::fs::write(&journal, &intact[..at]).unwrap();
        }
        let at = match what {
            "marker" => stage.join("swapping"),
            "stage" => stage.clone(),
            "journal" => journal.clone(),
            _ => journal.parent().unwrap().to_path_buf(),
        };
        let mode = at.metadata().unwrap().permissions();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o000)).unwrap();
        let context = format!("{what} {dropped}");
        for _ in 0..2 {
            let said = log(ok(&sb.cowwt(&repo, &["recover", "list"])));
            assert!(said.contains("没能收尾"), "{context}: {said}");
            assert!(!said.contains("没有保留的文件"), "{context}: {said}");
            assert!(said.contains("无法读取"), "{context}: {said}");
            assert!(said.contains(at.to_str().unwrap()), "{context}: {said}");
        }
        let code = sb.cowwt(&sb.root, &["uninstall"]).status.code();
        std::fs::set_permissions(&at, mode).unwrap();
        assert_eq!(code, Some(1), "{context}");
        std::fs::write(&journal, &intact).unwrap();
        ok(&sb.cowwt(&repo, &["recover", "list"]));
        assert!(read(&path).ends_with("the only copy\n"), "{context}");
        assert!(!journal.exists() && !stage.exists(), "{context}");
    }
}

/// 日志损坏或缺了一截时，暂存区里可能是唯一一份内容，不能据此清理。
#[cfg(target_os = "macos")]
#[test]
fn a_damaged_journal_never_costs_the_only_copy() {
    // 依次为：完整记录损坏、丢掉最后一条记录、最后一条记录残缺。
    for damage in ["altered", "dropped", "torn", "header"] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        let (path, journal, stage) = leave_the_only_copy_staged(&sb, &repo);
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

/// 认定归属之前，`.git` 被改成指向另一棵工作区：那一棵的登记不能受影响。
#[test]
fn the_registration_of_another_worktree_is_never_claimed() {
    for cancel in [false, true] {
        for relative in ["false", "true"] {
            let sb = Sandbox::new();
            let repo = sb.repo("repo");
            ok(&sb.native(&repo, &["config", "worktree.useRelativePaths", relative]));
            let other = [
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                "second",
                "../other",
            ];
            ok(&sb.native(&repo, &other));
            let other = sb.root.join("other");
            let before = snapshot(&repo.join(".git/worktrees/other"));
            let wt = sb.root.join("wt");
            let gate = stop_while_registering(&sb, &repo, &wt);
            let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
            gate.wait();
            std::fs::copy(other.join(".git"), wt.join(".git")).unwrap();
            if cancel {
                interrupt(run.id());
            }
            gate.open();
            let out = run.wait_with_output().unwrap();
            let context = format!("{cancel} {relative}: {}", log(&out));
            let code = if cancel { 130 } else { 128 };
            assert_eq!(out.status.code(), Some(code), "{context}");
            assert!(
                snapshot(&repo.join(".git/worktrees/other")) == before,
                "{context}"
            );
            ok(&sb.native(&other, &["status"]));
            assert_eq!(registered(&sb, &repo), 3, "{context}");
            assert!(!wt.join("a.txt").exists(), "{context}");
        }
    }
}

/// 每一项缓存都在装入的前一刻核对，不论规则写在哪里、是怎样变化的。
#[test]
fn ignore_rules_are_checked_right_before_installing() {
    for how in ["edit", "exclude", "global", "switch", "tracked"] {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        let global = sb.root.join("ignore");
        let own = repo.join(".gitignore");
        write(&own, "");
        sb.commit(&repo, "no rules");
        let (file, exclude) = (repo.join(".git/info/exclude"), "/.env\n/node_modules/\n");
        match how {
            "exclude" => write(&file, exclude),
            "global" => {
                write(&global, exclude);
                let path = global.to_str().unwrap();
                ok(&sb.native(&repo, &["config", "core.excludesFile", path]));
            }
            _ => write(&own, exclude),
        }
        write(&repo.join("b.txt"), "b\n");
        sb.commit(&repo, "rules");
        write(&repo.join(".env"), "DEMO=yes\n");
        write(&repo.join("node_modules/index.js"), "x\n");
        let hook = repo.join(".git/hooks/post-checkout");
        let told = sb.root.join("told");
        let script = format!("#!/bin/sh\necho \"$2\" > '{}'\n", told.display());
        executable(&hook, &script);
        let wt = sb.root.join("wt");
        let args = ["worktree", "add", "-b", "first", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, "add.cache-installing");
        assert!(!wt.join(".env").exists());
        match how {
            "edit" => write(&wt.join(".gitignore"), "cache/\n"),
            "exclude" => write(&file, ""),
            "global" => write(&global, ""),
            "switch" => {
                let args = [
                    "-c",
                    "core.hooksPath=/dev/null",
                    "switch",
                    "-q",
                    "--detach",
                    "HEAD~1",
                ];
                ok(&sb.native(&wt, &args));
            }
            _ => {
                write(&wt.join(".env"), "tracked\n");
                ok(&sb.native(&wt, &["add", "-f", ".env"]));
                std::fs::remove_file(wt.join(".env")).unwrap();
            }
        }
        let out = run.resume();
        let context = format!("{how}: {}", log(&out));
        assert!(!wt.join(".env").exists(), "{context}");
        let untracked = said(&sb, &wt, &["ls-files", "-o", "--exclude-standard"]);
        assert_eq!(untracked, "", "{context}");
        if how == "switch" {
            assert!(!out.status.success() && !told.exists(), "{context}");
        } else {
            ok(&out);
            assert_eq!(read(&told).trim(), rev(&sb, &wt, "HEAD"), "{context}");
        }
    }
}

/// 前几项已经装入之后规则才变化，后面的同样不带入。
#[test]
fn ignore_rules_are_checked_for_every_item() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".gitignore"), "node_modules/\ntarget/\n");
    sb.commit(&repo, "rules");
    write(&repo.join("node_modules/index.js"), "x\n");
    write(&repo.join("target/out"), "x\n");
    let wt = sb.root.join("wt");
    let args = ["worktree", "add", "-b", "first", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-installed");
    assert!(wt.join("node_modules").exists() && !wt.join("target").exists());
    write(&wt.join(".gitignore"), "node_modules/\n");
    let out = run.resume();
    ok(&out);
    assert_eq!(sb.status(&wt), " M .gitignore\n", "{}", log(&out));
    assert!(!wt.join("target").exists());
}

/// 全部内容装好之后、执行 hook 之前提交或切换分支：hook 不会收到过期的提交。
#[test]
fn hooks_never_receive_a_stale_commit() {
    for how in ["commit", "switch"] {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        write(&repo.join("b.txt"), "b\n");
        sb.commit(&repo, "second");
        let told = sb.root.join("told");
        let args = ["worktree", "add", "-b", "first", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, "add.finishing");
        let wt = sb.root.join("wt");
        let act: &[&str] = if how == "commit" {
            &["commit", "-q", "--allow-empty", "-m", "mine"]
        } else {
            &["switch", "-q", "--detach", "HEAD~1"]
        };
        ok(&sb.native(&wt, act));
        let script = format!("#!/bin/sh\necho \"$2\" > '{}'\n", told.display());
        executable(&repo.join(".git/hooks/post-checkout"), &script);
        let head = rev(&sb, &wt, "HEAD");
        let out = run.resume();
        assert_eq!(out.status.code(), Some(1), "{how}: {}", log(&out));
        assert!(!told.exists(), "{how}: {}", log(&out));
        assert_eq!(rev(&sb, &wt, "HEAD"), head, "{how}");
        assert!(
            !repo.join(".git/worktrees/wt/cowwt-owner").exists(),
            "{how}"
        );
    }
}

/// 工作区上方的目录换成链接之后，不能顺着它把文件放到别处。
#[test]
fn restoring_never_follows_links_above_the_worktree() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    std::fs::create_dir_all(sb.root.join("top/parent")).unwrap();
    let args = ["worktree", "add", "-b", "doomed", "../top/parent/wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.caching");
    let wt = sb.root.join("top/parent/wt");
    write(&wt.join("docs/mine"), "mine\n");
    interrupt(run.id());
    let run = run.until("rollback.quarantined");
    write(&wt.join("marker"), "");
    run.resume();
    let kept = sb.state(&repo).join("recovered");
    let kept = std::fs::read_dir(kept).unwrap().next().unwrap().unwrap();
    let id = kept.file_name().into_string().unwrap();
    let elsewhere = sb.root.join("elsewhere");
    for level in ["top/parent", "top"] {
        std::fs::create_dir_all(elsewhere.join("parent")).unwrap();
        let (at, moved) = (sb.root.join(level), sb.root.join("moved"));
        std::fs::rename(&at, &moved).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &at).unwrap();
        let out = sb.cowwt(&repo, &["recover", "restore", &id]);
        assert!(!out.status.success(), "{level}: {}", log(&out));
        assert!(log(&out).contains(at.to_str().unwrap()), "{}", log(&out));
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(elsewhere.join("parent")).unwrap().count(),
            0
        );
        assert_eq!(read(&kept.path().join("files/docs/mine")), "mine\n");
        std::fs::remove_file(&at).unwrap();
        std::fs::rename(&moved, &at).unwrap();
    }
    // 上级目录整个不在了，逐级重新建立。
    std::fs::rename(sb.root.join("top"), sb.root.join("moved")).unwrap();
    ok(&sb.cowwt(&repo, &["recover", "restore", &id]));
    assert_eq!(read(&wt.join("docs/mine")), "mine\n");
    assert!(!kept.path().exists());
}

/// 自定义过滤器执行期间，已经检出的文件在目标里。取消时全部撤销，别人的改动除外。
#[test]
fn cancelling_a_custom_filter_keeps_only_the_work_of_others() {
    for edit in ["", "a.txt", "src/m1/f1.txt", "new/mine"] {
        let sb = Sandbox::new();
        let gate = Gate::new(&sb, "smudge");
        let repo = repo_with_slow_filter(&sb, "slow", &format!("{}; cat", gate.script()));
        write(&repo.join("z/b.bin"), "z\n");
        write(&repo.join("z/.gitattributes"), "*.bin filter=slow\n");
        ok(&sb.native(&repo, &["config", "filter.slow.smudge", "cat"]));
        std::fs::remove_file(repo.join(".gitattributes")).unwrap();
        sb.commit(&repo, "only the last file is slow");
        let smudge = format!("{}; cat", gate.script());
        ok(&sb.native(&repo, &["config", "filter.slow.smudge", &smudge]));
        let wt = sb.root.join("wt");
        let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
        gate.wait();
        assert_eq!(read(&wt.join("a.txt")), "alpha\n");
        assert!(wt.join("src/m1/f1.txt").exists() && !wt.join("z/b.bin").exists());
        if !edit.is_empty() {
            // 长度不变，再把修改时间恢复原样，只有 ctime 或内容能看出改动。
            let at = wt.join(edit);
            let old = std::fs::read(&at).unwrap_or_else(|_| b"mine".to_vec());
            let time = at.metadata().and_then(|m| m.modified()).ok();
            write(&at, &"m".repeat(old.len()));
            if let Some(time) = time {
                let file = std::fs::File::options().write(true).open(&at).unwrap();
                file.set_modified(time).unwrap();
            }
        }
        interrupt(run.id());
        gate.open();
        let out = run.wait_with_output().unwrap();
        let said = log(&out);
        assert_eq!(out.status.code(), Some(130), "{edit}: {said}");
        assert_eq!(wt.exists(), !edit.is_empty(), "{edit}: {said}");
        if edit.is_empty() {
            assert_eq!(registered(&sb, &repo), 1);
            continue;
        }
        assert!(said.contains(&format!("\n  {edit}\n")), "{edit}: {said}");
        assert_eq!(said.matches("\n  ").count(), 1, "只列出别人的: {said}");
        assert!(read(&wt.join(edit)).starts_with("mm"), "{edit}");
        assert_eq!(registered(&sb, &repo), 2);
    }
}

/// 过滤过的文件在索引里有完整的记录，之后 `git status` 不必再执行过滤器。
#[test]
fn filtered_files_are_recorded_in_the_index() {
    let sb = Sandbox::new();
    let repo = repo_with_slow_filter(&sb, "gen", "tr a-z A-Z");
    write(&repo.join("dir/a.bin"), "a\n");
    write(&repo.join("dir/.gitattributes"), "*.bin filter=gen\n");
    write(&repo.join("dir/z.txt"), "z\n");
    sb.commit(&repo, "filtered inside a directory");
    let ran = sb.root.join("ran");
    let clean = format!("echo x >> '{}'; tr A-Z a-z", ran.display());
    ok(&sb.native(&repo, &["config", "filter.gen.clean", &clean]));
    ok(&sb.git(&repo, &["worktree", "add", "-b", "first", "../wt"]));
    let wt = sb.root.join("wt");
    assert_eq!(read(&wt.join("dir/a.bin")), "A\n");
    // 避开索引与文件在同一时刻写入时 git 自己的重新核对。
    let recorded = said(&sb, &wt, &["ls-files", "--debug", "dir/a.bin", "slow.bin"]);
    assert_eq!(recorded.matches("size: 2").count(), 1, "{recorded}");
    assert_eq!(recorded.matches("size: 5").count(), 1, "{recorded}");
    assert_eq!(sb.status(&wt), "");
}

/// 自定义过滤器执行期间与原生检出一样占用索引：别人无法在其中暂存，但可以改动文件。
#[test]
fn a_custom_filter_holds_the_index_like_native_git() {
    let sb = Sandbox::new();
    let (repo, gate) = custom_repo(&sb);
    let wt = sb.root.join("wt");
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    write(&wt.join("y"), "mine");
    let add = sb.native(&wt, &["add", "y"]);
    assert!(text(&add.stderr).contains("index.lock"), "{}", log(&add));
    write(&wt.join("a.txt"), "ALPHA\n");
    write(&wt.join("src/m1/f1.txt"), "early\n");
    gate.open();
    ok(&run.wait_with_output().unwrap());
    assert_eq!(
        said(&sb, &wt, &["status", "--porcelain"]),
        " M a.txt\n M src/m1/f1.txt\n?? y\n"
    );
    assert_eq!(read(&wt.join("a.txt")), "ALPHA\n");
}

/// 自定义过滤器执行期间，目录变成了另一个仓库：不再继续写入。
#[test]
fn a_custom_filter_stops_when_the_directory_becomes_another_repository() {
    let sb = Sandbox::new();
    let (repo, gate) = custom_repo(&sb);
    write(&repo.join(".env"), "DEMO=yes\n");
    let wt = sb.root.join("wt");
    let run = spawn(&sb, &repo, &["worktree", "add", "-b", "first", "../wt"]);
    gate.wait();
    std::fs::rename(wt.join(".git"), wt.join("old-pointer")).unwrap();
    ok(&sb.native(&wt, &["init", "-q"]));
    gate.open();
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(128), "{}", log(&out));
    assert!(!wt.join("slow.bin").exists() && !wt.join("src/m2").exists());
    assert!(!wt.join(".env").exists());
    assert!(wt.join(".git/HEAD").exists() && wt.join("old-pointer").exists());
}

/// exFAT 这类卷既不能不覆盖地改名，也没有硬链接，还会多出 `._` 开头的伴随文件：
/// 整个创建交给 git，结果与原生命令相同。测试卷由 `COWWT_TEST_PLAIN_DIR` 指定。
#[cfg(target_os = "macos")]
#[test]
fn volumes_without_exclusive_rename_are_left_to_git() {
    let Some(dir) = std::env::var_os("COWWT_TEST_PLAIN_DIR") else {
        return;
    };
    let sb = Sandbox::new();
    let tmp = tempfile::tempdir_in(dir).unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    ok(&sb.native(&repo, &["init", "-q"]));
    write(&repo.join(".gitignore"), "node_modules/\n");
    write(&repo.join("a.txt"), "alpha\n");
    write(&repo.join("src/f.txt"), "file\n");
    sb.commit(&repo, "init");
    write(&repo.join("node_modules/a/index.js"), "a\n");
    let out = sb.git(&repo, &["worktree", "add", "-b", "first", "../wt"]);
    ok(&out);
    let wt = tmp.path().join("wt");
    assert_eq!(read(&wt.join("a.txt")), "alpha\n", "{}", log(&out));
    assert_eq!(read(&wt.join("src/f.txt")), "file\n");
    assert_eq!(sb.status(&wt), "", "{}", log(&out));
    assert_eq!(registered(&sb, &repo), 2);
    ok(&sb.native(&wt, &["commit", "-q", "--allow-empty", "-m", "works"]));
}

/// 建立基线时询问忽略规则用的是它自己的索引：主工作区的索引一直在变，缓存照样带入。
#[test]
fn a_busy_main_index_does_not_cost_the_baseline_its_caches() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let caches = ["node_modules/a/index.js", "target/out", ".venv/pyvenv.cfg"];
    for cache in caches {
        write(&repo.join(cache), "a\n");
    }
    let index = repo.join(".git/index");
    let stop = AtomicBool::new(false);
    let out = std::thread::scope(|scope| {
        // 像编辑器反复刷新状态那样，不断换上内容相同的新索引文件。
        scope.spawn(|| {
            let fresh = repo.join(".git/index.fresh");
            while !stop.load(Ordering::Relaxed) {
                std::fs::copy(&index, &fresh).unwrap();
                std::fs::rename(&fresh, &index).unwrap();
            }
        });
        let out = sb.cowwt(&repo, &["baseline", "refresh"]);
        stop.store(true, Ordering::Relaxed);
        out
    });
    ok(&out);
    assert!(!log(&out).contains("未能带入缓存"), "{}", log(&out));
    let trees = repo.join(".git/cowwt/baseline");
    let kept = std::fs::read_dir(&trees)
        .unwrap()
        .flatten()
        .filter(|generation| {
            let tree = generation.path().join("tree");
            caches.iter().all(|cache| tree.join(cache).exists())
        })
        .count();
    assert_eq!(kept, 1, "{}", log(&out));
}

/// git 的批量查询会去掉行尾的回车：名字以回车结尾的文件必须按它自己的规则检出，
/// 不能被当成去掉回车后的另一个文件。
#[cfg(unix)]
#[test]
fn names_ending_in_a_carriage_return_get_their_own_rules() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("data"), "a\n");
    write(&repo.join("data\r"), "b\n");
    sb.commit(&repo, "files");
    // 磁盘上的内容还是加入规则之前的样子，恰好等于按另一个文件的规则检出的结果。
    write(
        &repo.join(".gitattributes"),
        "* text eol=crlf\ndata -text\n",
    );
    sb.commit(&repo, "rules");
    ok(&sb.git(&repo, &["worktree", "add", "-b", "first", "../wt"]));
    ok(&sb.native(&repo, &["worktree", "add", "-b", "second", "../native"]));
    let (wt, native) = (sb.root.join("wt"), sb.root.join("native"));
    for name in ["data", "data\r", "a.txt"] {
        let (got, want) = (read(&wt.join(name)), read(&native.join(name)));
        assert_eq!(got, want, "{name:?}");
    }
    assert_eq!(read(&wt.join("data\r")), "b\r\n");
    assert_eq!(sb.status(&wt), "");
}
