//! 删除、基线、去重、并发与中断。

mod common;
use common::*;
#[cfg(unix)]
use std::process::Command;

fn listing(sb: &Sandbox, repo: &std::path::Path) -> usize {
    text(&sb.native(repo, &["worktree", "list"]).stdout)
        .lines()
        .count()
}

#[test]
fn removal_harvests_caches_into_the_baseline() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    settle();
    write(&wt.join("node_modules/fresh/i.js"), "fresh");
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    let out = sb.git(&repo, &["worktree", "remove", "../wt"]);
    assert_eq!(text(&ok(&out).stdout), "");
    assert!(!wt.exists());
    assert!(
        repo.join(".git/cowwt/baseline.json").exists(),
        "应自动反哺基线"
    );
    // 基线对 git 不可见，且不影响仓库状态。
    assert_eq!(listing(&sb, &repo), 1);
    assert_eq!(sb.status(&repo), "");

    ok(&sb.git(&repo, &["worktree", "add", "../next"]));
    let next = sb.root.join("next");
    assert_eq!(read(&next.join("node_modules/fresh/i.js")), "fresh");
    assert_eq!(sb.status(&next), "");
    let status = text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
    assert!(status.contains("node_modules"), "{status}");
    ok(&sb.cowwt(&repo, &["baseline", "clear"]));
    assert!(!repo.join(".git/cowwt/baseline.json").exists());
}

/// 进程或它的某个线程此刻是否被调到了后台优先级；这个平台上查不了时为 `None`。
fn lowered(pid: u32) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        // 系统不让查询另一个进程的调度类别，但后台类别的调度优先级固定压到 4。
        let out = Command::new("ps")
            .args(["-o", "pri=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let priority: i64 = text(&out.stdout).trim().parse().ok()?;
        Some(priority <= 4)
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: 只读取本进程的优先级。
        let own = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } as i64;
        let threads = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        let nice = |stat: String| -> Option<i64> {
            // 第 19 项；进程名里可能有空格，从右括号之后数起。
            let rest = stat.rsplit_once(')')?.1;
            rest.split_whitespace().nth(16)?.parse().ok()
        };
        Some(threads.flatten().any(|t| {
            std::fs::read_to_string(t.path().join("stat"))
                .ok()
                .and_then(nice)
                .is_some_and(|n| n > own)
        }))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// 移除工作区时用户正等着命令返回：移交缓存与新建一样按普通优先级做完，
/// 不放到后台优先级里慢慢来。
#[test]
fn removal_hands_caches_over_without_lowering_its_priority() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    // 显式重建基线没有人等着，照旧在后台优先级：以此确认这里查得出来。
    let run = sb.pause_at(&repo, "cowwt", &["baseline", "refresh"], "add.caching");
    let explicit = lowered(run.id());
    ok(&run.resume());
    ok(&sb.cowwt(&repo, &["baseline", "clear"]));

    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    settle();
    write(&wt.join("node_modules/fresh/i.js"), "fresh");
    let run = sb.pause_at(
        &repo,
        "git",
        &["worktree", "remove", "../wt"],
        "add.caching",
    );
    let waiting = lowered(run.id());
    let out = run.resume();
    assert_eq!(text(&ok(&out).stdout), "");
    assert!(!wt.exists());
    let status = text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
    assert!(status.contains("node_modules"), "{status}");
    if let (Some(explicit), Some(waiting)) = (explicit, waiting) {
        assert!(explicit, "显式重建基线应在后台优先级");
        assert!(!waiting, "移除工作区时不应调到后台优先级");
    }
}

/// 所在目录已经从默认分支删除的缓存到不了新工作区，重建时不再带上：留着只会让以后
/// 每次重建都多克隆一遍。
#[test]
fn rebuilding_drops_caches_whose_directory_is_gone() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("packages/a/a.txt"), "a");
    sb.commit(&repo, "package");
    write(&repo.join("node_modules/old/i.js"), "old");
    write(&repo.join("packages/a/node_modules/dep/i.js"), "dep");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    let status = || text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
    assert!(status().contains("packages/a/node_modules"), "{}", status());

    ok(&sb.native(&repo, &["rm", "-rq", "packages/a"]));
    sb.commit(&repo, "drop the package");
    // 只剩基线带着缓存。
    std::fs::remove_dir_all(repo.join("packages")).unwrap();
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    assert!(status().contains("node_modules"), "{}", status());
    assert!(!status().contains("packages"), "{}", status());
    let generations = std::fs::read_dir(repo.join(".git/cowwt/baseline")).unwrap();
    for generation in generations.flatten() {
        assert!(!generation.path().join("tree/packages").exists());
    }

    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/old/i.js")), "old");
    assert!(!new.join("packages").exists());
    assert_eq!(sb.status(&new), "");
}

/// 上一代的提交已经找不到（被回收）也不影响：要比的是两代热基线自己的文件，不是提交。
#[test]
fn caches_built_for_a_commit_that_is_gone_are_kept() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    let status = || text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);

    let state = repo.join(".git/cowwt/baseline.json");
    let head = text(&ok(&sb.native(&repo, &["rev-parse", "HEAD"])).stdout);
    let gone = "0123456789".repeat(head.trim().len() / 10);
    write(&state, &read(&state).replace(head.trim(), &gone));
    assert!(status().contains("node_modules"), "{}", status());

    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    assert!(status().contains("node_modules"), "{}", status());
    assert!(status().contains(head.trim()), "{}", status());
}

/// 上级目录完全没有被跟踪的缓存（用带斜杠的模式写明）照样到得了新工作区，重建时接着带上。
#[test]
fn rebuilding_keeps_caches_inside_untracked_directories() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".gitignore"), "node_modules/\nvendor/\n");
    write(&repo.join(".worktreeinclude"), "vendor/ruby/bundle\n");
    sb.commit(&repo, "vendor");
    write(&repo.join("vendor/ruby/bundle/gem.rb"), "gem");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    std::fs::remove_dir_all(repo.join("vendor")).unwrap();
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));

    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("vendor/ruby/bundle/gem.rb")), "gem");
    assert_eq!(sb.status(&new), "");
}

/// 把锁文件换成目录：任何用户都打不开它，包括 root。
fn unopenable(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    std::fs::create_dir_all(path).unwrap();
}

/// 登记仓库只是为了卸载时清理，登记不上不该让已经换好的基线算作失败。
#[test]
fn a_registry_that_cannot_be_locked_does_not_fail_a_hand_over() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    settle();
    write(&wt.join("node_modules/fresh/i.js"), "fresh");
    unopenable(&sb.home.join(".cowwt/repos.lock"));

    let out = sb.cowwt(&repo, &["remove", "--warm", "../wt"]);
    assert_eq!(text(&ok(&out).stderr), "");
    assert!(!wt.exists());
    let out = sb.cowwt(&repo, &["baseline", "refresh"]);
    assert!(text(&ok(&out).stdout).contains("node_modules"));
}

/// 仓库锁文件打不开时没有可收尾的遗留事务，移除照常进行，不为此出声。
#[test]
fn a_repository_lock_that_cannot_be_opened_stays_quiet() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    assert!(repo.join(".git/cowwt").is_dir());
    unopenable(&repo.join(".git/cowwt.lock"));

    let out = sb.git(&repo, &["worktree", "remove", "../wt"]);
    assert_eq!(
        (text(&ok(&out).stdout), text(&out.stderr)),
        (String::new(), String::new())
    );
    assert!(!wt.exists());
}

#[test]
fn removal_without_new_caches_or_unmerged_does_not_harvest() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    ok(&sb.git(&repo, &["worktree", "add", "../same"]));
    ok(&sb.git(&repo, &["worktree", "remove", "same"]));
    ok(&sb.git(&repo, &["worktree", "add", "../ahead"]));
    let ahead = sb.root.join("ahead");
    write(&ahead.join("b.txt"), "b");
    sb.commit(&ahead, "ahead");
    write(&ahead.join("node_modules/new/i.js"), "x");
    ok(&sb.git(&repo, &["worktree", "remove", "../ahead"]));
    assert!(!repo.join(".git/cowwt/baseline.json").exists());
}

#[test]
fn removal_refusals_match_native() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    write(&wt.join("new.txt"), "x");
    for args in [
        &["worktree", "remove", "../wt"][..],
        &["worktree", "remove", "../missing"],
        &["worktree", "remove", "."],
        &["worktree", "remove"],
    ] {
        let (a, b) = (sb.git(&repo, args), sb.native(&repo, args));
        assert_eq!(
            (a.status.code(), a.stdout, a.stderr),
            (b.status.code(), b.stdout, b.stderr),
            "{args:?}"
        );
    }
    assert!(wt.join("new.txt").exists());
    ok(&sb.git(&repo, &["worktree", "remove", "--force", "../wt"]));
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert_eq!(listing(&sb, &repo), 1);
}

#[test]
fn compact_shares_existing_worktrees() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let big = "dep\n".repeat(5000);
    write(&repo.join("node_modules/p/i.js"), &big);
    ok(&sb.native(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    write(&wt.join("node_modules/p/i.js"), &big);
    write(&wt.join("node_modules/p/own.js"), &"own\n".repeat(5000));
    write(&wt.join("src/m2/f2.txt"), &"edited\n".repeat(2000));
    let f = "src/m1/f1.txt";
    assert!(!sb.cloned(&repo.join(f), &wt.join(f)) || cfg!(windows));
    // 时间戳对不上索引、内容却没变的文件也应当共享。
    for dir in [&repo, &wt] {
        let file = std::fs::File::options()
            .write(true)
            .open(dir.join("src/m3/f3.txt"))
            .unwrap();
        file.set_modified(std::time::SystemTime::now()).unwrap();
    }
    let before = snapshot(&wt);
    let mtime = wt.join(f).metadata().unwrap().modified().unwrap();
    settle();

    let out = text(&ok(&sb.cowwt(&repo, &["compact", "--all"])).stdout);
    assert!(out.contains("新共享 40 个文件"), "{out}");
    assert_eq!(snapshot(&wt), before);
    assert_eq!(wt.join(f).metadata().unwrap().modified().unwrap(), mtime);
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        assert!(sb.cloned(&repo.join(f), &wt.join(f)));
        assert!(sb.cloned(
            &repo.join("node_modules/p/i.js"),
            &wt.join("node_modules/p/i.js")
        ));
        let again = text(&ok(&sb.cowwt(&wt, &["compact"])).stdout);
        assert!(again.contains("新共享 0 个文件"), "{again}");
    }
    assert_eq!(sb.status(&wt), " M src/m2/f2.txt\n");
    let stats = text(&ok(&sb.cowwt(&repo, &["stats"])).stdout);
    assert!(stats.contains("合计"), "{stats}");
}

#[test]
fn concurrent_creation() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    if sb.supports_cow() {
        ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    }
    std::thread::scope(|s| {
        for i in 0..6 {
            let (sb, repo) = (&sb, &repo);
            s.spawn(move || ok(&sb.git(repo, &["worktree", "add", &format!("../p{i}")])).status);
        }
        if sb.supports_cow() {
            let (sb, repo) = (&sb, &repo);
            s.spawn(move || ok(&sb.cowwt(repo, &["baseline", "refresh"])).status);
        }
    });
    let reference = snapshot(&repo);
    for i in 0..6 {
        let wt = sb.root.join(format!("p{i}"));
        assert_eq!(sb.status(&wt), "");
        if sb.supports_cow() {
            assert_eq!(snapshot(&wt), reference);
        }
    }
    assert_eq!(listing(&sb, &repo), 7);
}

/// git 读到登记了一半的工作区会直接退出，因此创建和删除都必须等对方登记完。
#[test]
fn waits_for_registration_in_progress() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../old"]));
    let half = repo.join(".git/worktrees/half");
    for args in [
        &["worktree", "add", "../wt"][..],
        // 不加速、整个转交给 git 的写法。
        &["worktree", "add", "--no-checkout", "../bare"],
        &["worktree", "remove", "../old"],
    ] {
        let lock = repo.join(".git/cowwt/worktrees.lock");
        let registering = cowwt_core::lock::FileLock::wait(&lock).unwrap();
        write(&half.join("commondir"), "");
        write(&half.join("HEAD"), "ref: refs/heads/half\n");
        write(&half.join("gitdir"), "/nowhere/.git\n");
        let native = sb.native(&repo, &["worktree", "list"]);
        assert!(!native.status.success(), "原生 git 应当报错");
        std::thread::scope(|s| {
            let run = s.spawn(|| sb.git(&repo, args));
            std::thread::sleep(std::time::Duration::from_millis(400));
            std::fs::remove_dir_all(&half).unwrap();
            drop(registering);
            ok(&run.join().unwrap());
        });
    }
    assert_eq!(sb.status(&sb.root.join("wt")), "");
    assert!(sb.root.join("bare/.git").exists() && !sb.root.join("bare/a.txt").exists());
    assert!(!sb.root.join("old").exists());
}

/// 转交给 git 的创建只在登记阶段持锁，之后的检出与 hook 不会挡住别人。
#[cfg(unix)]
#[test]
fn handed_over_creation_locks_only_while_registering() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".cowwt.toml"), "enabled = false\n");
    // 两个 hook 分别停在登记之前与登记之后，等测试放行。
    for name in ["reference-transaction", "post-checkout"] {
        let hook = repo.join(".git/hooks").join(name);
        let at = sb.root.join(name);
        write(
            &hook,
            &format!(
                "#!/bin/sh\ntouch '{0}.at'\nfor i in $(seq 200); do [ -f '{0}.go' ] && exit 0; sleep 0.05; done\nexit 1\n",
                at.display()
            ),
        );
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let until = |done: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !done() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    };
    let held = || cowwt_core::lock::is_held(&repo.join(".git/cowwt/worktrees.lock"));
    std::thread::scope(|s| {
        let add = s.spawn(|| sb.git(&repo, &["worktree", "add", "-b", "x", "../wt"]));
        let before = until(&|| sb.root.join("reference-transaction.at").exists()) && held();
        write(&sb.root.join("reference-transaction.go"), "");
        let after = until(&|| sb.root.join("post-checkout.at").exists()) && until(&|| !held());
        write(&sb.root.join("post-checkout.go"), "");
        ok(&add.join().unwrap());
        assert!(before, "登记期间应当持锁");
        assert!(after, "登记完成后应当立即放开");
    });
}

/// PATH 里的 git 可能是包装脚本，转交之后又执行回 cowwt。
#[cfg(unix)]
#[test]
fn wrapper_scripts_do_not_loop() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let shim = sb.shims().join("git");
    let wrapper = sb.root.join("wrap/git");
    let runs = sb.root.join("runs");
    // 查询仓库与转交各经过两遍：里层认出自己是被转交的，第二遍就改用系统里的 git。
    // 认不出来会一层套一层，超过次数由脚本报错，不必计时。
    const LIMIT: usize = 4;
    write(
        &wrapper,
        &format!(
            "#!/bin/sh\necho x >> '{0}'\n[ $(wc -l < '{0}') -le {LIMIT} ] || exit 9\nexec '{1}' \"$@\"\n",
            runs.display(),
            shim.display()
        ),
    );
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = Command::new(&shim);
    sb.env(&mut cmd, &repo);
    let path = std::env::join_paths([
        sb.shims(),
        sb.root.join("wrap"),
        "/usr/bin".into(),
        "/bin".into(),
    ]);
    ok(&cmd
        .env("PATH", path.unwrap())
        .args(["worktree", "add", "--no-checkout", "../wt"])
        .output()
        .unwrap());
    assert!(runs.exists(), "没有经过包装脚本");
    assert_eq!(listing(&sb, &repo), 2);
}

/// 用一个会挂起的 smudge 过滤器把检出停在半途，再发送信号。
#[cfg(unix)]
#[test]
fn interruption_rolls_back_completely() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".gitattributes"), "slow.bin filter=slow\n");
    write(&repo.join("slow.bin"), "s\n");
    sb.commit(&repo, "slow file");
    let flag = sb.root.join("started");
    let smudge = format!("touch '{}'; sleep 20; cat", flag.display());
    ok(&sb.native(&repo, &["config", "filter.slow.smudge", &smudge]));
    // 让源里的文件失效，迫使 git 重新检出并进入过滤器。
    write(&repo.join("slow.bin"), "dirty\n");
    let mut cmd = Command::new(sb.shims().join("git"));
    sb.env(&mut cmd, &repo);
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .args(["worktree", "add", "-b", "doomed", "../wt"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..500 {
        if flag.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(flag.exists(), "没有进入检出阶段");
    // 终端里的 Ctrl+C 会发给整个前台进程组。
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(!sb.root.join("wt").exists());
    assert_eq!(listing(&sb, &repo), 1);
    // 与原生 git 一样保留分支。
    ok(&sb.native(&repo, &["rev-parse", "--verify", "refs/heads/doomed"]));
}

#[cfg(unix)]
#[test]
fn failed_checkout_rolls_back() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".gitattributes"), "bad.bin filter=bad\n");
    write(&repo.join("bad.bin"), "s\n");
    sb.commit(&repo, "bad file");
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", "false"]));
    ok(&sb.native(&repo, &["config", "filter.bad.required", "true"]));
    write(&repo.join("bad.bin"), "dirty\n");
    let out = sb.git(&repo, &["worktree", "add", "-b", "doomed", "../wt"]);
    assert_eq!(out.status.code(), Some(128), "{}", text(&out.stderr));
    assert!(!sb.root.join("wt").exists());
    assert_eq!(listing(&sb, &repo), 1);
    // 与原生 git 一样保留分支。
    ok(&sb.native(&repo, &["rev-parse", "--verify", "refs/heads/doomed"]));
}

#[test]
fn explicit_commands_and_default_location() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.cowwt(&repo, &["add", "-b", "feat/pay"]));
    let wt = sb.root.join("repo.worktrees/feat-pay");
    assert_eq!(sb.status(&wt), "");
    let out = sb.cowwt(&repo, &["remove", "--warm", wt.to_str().unwrap()]);
    if sb.supports_cow() {
        ok(&out);
        assert!(repo.join(".git/cowwt/baseline.json").exists());
    } else {
        assert!(!out.status.success() && wt.exists(), "无法反哺时不能删除");
    }
    ok(&sb.cowwt(&repo, &["doctor"]));
}

/// 叠加挂载的缓存显示在另一个卷上：体检照常检查其余的文件，也能用 `remove --warm` 移交。
/// 需要没有 reflink 的卷和 fuse-overlayfs，由 CI 的 ext4 任务覆盖。
#[cfg(target_os = "linux")]
#[test]
fn overlaid_caches_can_be_audited_and_handed_over() {
    let sb = Sandbox::new();
    if sb.supports_cow() || !cowwt_core::fs::overlay::available() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".cowwt.local.toml"), "fallback = \"overlay\"\n");
    cache(&repo, "node_modules", "old");
    aged(&repo.join("node_modules"), 600);
    sb.baseline(&repo, &["refresh"]);
    let wt = sb.add(&repo, "wt");
    assert_eq!(from(&wt, "node_modules").as_deref(), Some("old"));
    let list = text(&ok(&sb.cowwt(&repo, &["overlay", "list"])).stdout);
    assert!(list.contains("已挂载"), "{list}");

    let said = text(&ok(&sb.cowwt(&repo, &["doctor", "--verify-content"])).stdout);
    assert_eq!(said.matches("没有发现问题").count(), 2, "{said}");

    write(&wt.join("node_modules/from"), "new");
    write(&wt.join("node_modules/more/i.js"), "new");
    ok(&sb.cowwt(&repo, &["remove", "--warm", "--force", "../wt"]));
    assert!(!wt.exists());
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, "node_modules").as_deref(), Some("new"));
    assert_eq!(read(&tree.join("node_modules/dep/i.js")), "old");
    let next = sb.add(&repo, "next");
    assert_eq!(from(&next, "node_modules").as_deref(), Some("new"));
}

/// 需要没有 reflink 的卷和 fuse-overlayfs，由 CI 的 ext4 任务覆盖。
#[cfg(target_os = "linux")]
#[test]
fn overlay_shares_baseline_caches() {
    let sb = Sandbox::new();
    if sb.supports_cow() || !cowwt_core::fs::overlay::available() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".cowwt.local.toml"), "fallback = \"overlay\"\n");
    write(&repo.join("node_modules/p/i.js"), "shared");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    let file = wt.join("node_modules/p/i.js");
    assert_eq!(read(&file), "shared");
    let list = || text(&ok(&sb.cowwt(&repo, &["overlay", "list"])).stdout);
    assert!(list().contains("已挂载"), "{}", list());
    write(&file, "private");
    assert_eq!(read(&repo.join("node_modules/p/i.js")), "shared");
    ok(&sb.git(&repo, &["worktree", "add", "../second"]));
    assert_eq!(read(&sb.root.join("second/node_modules/p/i.js")), "shared");
    for name in ["../wt", "../second"] {
        ok(&sb.git(&repo, &["worktree", "remove", name]));
    }
    assert!(!wt.exists());
    assert!(list().contains("没有登记"), "{}", list());
}
