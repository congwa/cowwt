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

/// 基线正被别的命令重建时，移除不排队等它：这一次不移交，照常删除，也不出声。
/// 排队只会让后来的把基线从头再建一遍，而最后留下来的只有一份。
/// 明确要求移交（`--warm`）的照旧等待。
#[test]
fn removal_does_not_queue_for_a_busy_baseline() {
    let limit = std::time::Duration::from_secs(60);
    for holder in ["remove", "refresh"] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        write(&repo.join("node_modules/old/i.js"), "old");
        for name in ["one", "two", "three"] {
            ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}")]));
        }
        settle();
        for name in ["one", "two", "three"] {
            let cache = sb.root.join(name).join("node_modules").join(name);
            write(&cache.join("i.js"), name);
        }
        // 停在重建基线的途中：此时它独占着基线。
        let busy = match holder {
            "remove" => sb.pause_at(
                &repo,
                "git",
                &["worktree", "remove", "../one"],
                "add.caching",
            ),
            _ => sb.pause_at(&repo, "cowwt", &["baseline", "refresh"], "add.caching"),
        };

        let two = sb.start(&repo, "git", &["worktree", "remove", "../two"]);
        let out = finish_within(two, limit);
        assert_eq!(
            (text(&ok(&out).stdout), text(&out.stderr)),
            (String::new(), String::new()),
            "{holder}"
        );
        assert!(!sb.root.join("two").exists(), "{holder}");

        let mut asked = sb.start(&repo, "cowwt", &["remove", "--warm", "../three"]);
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert!(asked.try_wait().unwrap().is_none(), "{holder}: 应当在等待");
        assert!(sb.root.join("three").exists(), "{holder}");

        ok(&busy.resume());
        ok(&finish_within(asked, limit));
        assert!(!sb.root.join("three").exists(), "{holder}");
        // 最后一次移交留了下来；没有移交的那个工作区的缓存不在里面。
        ok(&sb.git(&repo, &["worktree", "add", "../next"]));
        let next = sb.root.join("next");
        assert_eq!(read(&next.join("node_modules/three/i.js")), "three");
        assert!(!next.join("node_modules/two").exists(), "{holder}");
        assert_eq!(sb.status(&next), "");
    }
}

/// 让正在进行的移交带不进 `node_modules`：克隆前后各改一次，两次尝试都发现源在变化。
fn spoil(run: Paused, file: &std::path::Path) -> std::process::Output {
    write(file, "1");
    let run = run.until("add.cache-recloned");
    write(file, "2");
    run.resume()
}

/// 缓存没能带进新的一代时不切换：换过去就等于把现有基线里的这份缓存丢了。
#[test]
fn a_hand_over_that_loses_a_cache_keeps_the_current_baseline() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    // 之后基线是唯一带着缓存的来源。
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    for name in ["auto", "asked"] {
        ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}")]));
    }
    settle();
    for name in ["auto", "asked"] {
        let wt = sb.root.join(name);
        assert_eq!(read(&wt.join("node_modules/old/i.js")), "old");
        write(&wt.join("node_modules/fresh/i.js"), name);
    }
    let kept = |what: &str| {
        let status = text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
        assert!(status.contains("node_modules"), "{what}: {status}");
    };

    // 自动移交：不出声，工作区照常删除。
    let auto = sb.root.join("auto");
    let args = ["worktree", "remove", "../auto"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-cloned");
    let out = spoil(run, &auto.join("node_modules/old/i.js"));
    assert_eq!(
        (text(&ok(&out).stdout), text(&out.stderr)),
        (String::new(), String::new())
    );
    assert!(!auto.exists());
    kept("auto");

    // 明确要求移交或重建的：说明原因并以非零退出，工作区留着。
    let asked = sb.root.join("asked");
    for args in [
        &["remove", "--warm", "../asked"][..],
        &["baseline", "refresh", "--from", "../asked"],
    ] {
        let run = sb.pause_at(&repo, "cowwt", args, "add.cache-cloned");
        let out = spoil(run, &asked.join("node_modules/old/i.js"));
        assert!(!out.status.success(), "{args:?}");
        let said = text(&out.stderr);
        assert!(said.contains("保留现有的热基线"), "{args:?}: {said}");
        assert!(asked.exists(), "{args:?}");
        kept(args[0]);
    }

    ok(&sb.git(&repo, &["worktree", "add", "../next"]));
    let next = sb.root.join("next");
    assert_eq!(read(&next.join("node_modules/old/i.js")), "old");
    assert!(!next.join("node_modules/fresh").exists());
    assert_eq!(sb.status(&next), "");
}

/// 基线只是正被新建的工作区读取时，移除等它读完再移交，不把新装的依赖丢掉。
#[test]
fn removal_waits_for_readers_of_the_baseline() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    settle();
    write(&wt.join("node_modules/fresh/i.js"), "fresh");

    // 停在克隆基线的途中：此时它持着基线的共享锁。
    let args = ["worktree", "add", "../reader"];
    let reading = sb.pause_at(&repo, "git", &args, "add.caching");
    let mut removing = sb.start(&repo, "git", &["worktree", "remove", "../wt"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(removing.try_wait().unwrap().is_none(), "应当在等读取方");
    ok(&reading.resume());
    let out = finish_within(removing, std::time::Duration::from_secs(60));
    assert_eq!(
        (text(&ok(&out).stdout), text(&out.stderr)),
        (String::new(), String::new())
    );
    assert!(!wt.exists());
    assert_eq!(
        read(&sb.root.join("reader/node_modules/old/i.js")),
        "old",
        "读取方不受影响"
    );

    ok(&sb.git(&repo, &["worktree", "add", "../next"]));
    let next = sb.root.join("next");
    assert_eq!(read(&next.join("node_modules/fresh/i.js")), "fresh");
    assert_eq!(sb.status(&next), "");
}

/// 新建名为 `name` 的工作区时 git 自己说的那一句；除此之外不应再有别的输出。
fn preparing(name: &str) -> String {
    format!("Preparing worktree (new branch '{name}')\n")
}

/// 分支还没有合并的工作区移除时不移交缓存。
fn unmerged(sb: &Sandbox, wt: &std::path::Path) {
    write(&wt.join("b.txt"), "b");
    sb.commit(wt, "ahead");
}

/// 正在被 git 删除的工作区随时会消失，新建时不把它选作来源。
#[test]
fn creation_avoids_a_worktree_that_is_being_removed() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    unmerged(&sb, &wt);
    // 缓存比主工作区多一项：不看标记的话，选中的会是它。
    write(&wt.join("node_modules/fresh/i.js"), "fresh");
    write(&wt.join("target/debug/out"), "built");

    let args = ["worktree", "remove", "../wt"];
    let removing = sb.pause_at(&repo, "git", &args, "remove.leaving");
    let adding = sb.start(&repo, "git", &["worktree", "add", "../new"]);
    ok(&finish_within(adding, std::time::Duration::from_secs(60)));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/old/i.js")), "old");
    assert!(
        !new.join("node_modules/fresh").exists(),
        "取自正在移除的工作区"
    );
    assert!(!new.join("target").exists(), "取自正在移除的工作区");
    assert_eq!(sb.status(&new), "");

    let out = removing.resume();
    assert_eq!(text(&ok(&out).stderr), "");
    assert!(!wt.exists());
    // 标记随移除结束而消失，不留在状态目录里。
    assert!(!repo.join(".git/cowwt/leaving").exists());
}

/// 移除被强制终止后，那个工作区可能已经删到一半：只要还登记在册就不再作为来源，
/// 再次移除它之后不留痕迹。
#[test]
fn creation_avoids_a_worktree_whose_removal_was_interrupted() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    for name in ["wt", "other"] {
        ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}")]));
        unmerged(&sb, &sb.root.join(name));
    }
    let wt = sb.root.join("wt");
    write(&wt.join("node_modules/fresh/i.js"), "fresh");
    write(&wt.join("target/debug/out"), "built");

    let args = ["worktree", "remove", "../wt"];
    sb.pause_at(&repo, "git", &args, "remove.leaving").kill();
    assert!(wt.exists());
    // 别的移除顺带清理遗留文件时，不把这个标记当成垃圾。
    ok(&sb.git(&repo, &["worktree", "remove", "--force", "../other"]));
    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/old/i.js")), "old");
    assert!(!new.join("node_modules/fresh").exists());
    assert!(!new.join("target").exists());
    assert_eq!(sb.status(&new), "");

    let out = sb.git(&repo, &["worktree", "remove", "--force", "../wt"]);
    assert_eq!(text(&ok(&out).stderr), "");
    assert!(!wt.exists());
    assert!(!repo.join(".git/cowwt/leaving").exists());
}

/// 新建正从某个工作区克隆缓存时，移除它的命令等克隆完再让 git 删除。
#[test]
fn removal_waits_for_a_creation_that_is_cloning_from_it() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    unmerged(&sb, &wt);
    // 只有它带着缓存。
    write(&wt.join("node_modules/fresh/i.js"), "fresh");

    // 停在选好来源、还没开始克隆的时候。
    let args = ["worktree", "add", "../new"];
    let adding = sb.pause_at(&repo, "git", &args, "add.caching");
    let mut removing = sb.start(&repo, "git", &["worktree", "remove", "../wt"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(removing.try_wait().unwrap().is_none(), "应当在等读取方");
    assert_eq!(read(&wt.join("node_modules/fresh/i.js")), "fresh");
    // 这期间开始的新建不再选它，也不为它等待。
    ok(&sb.git(&repo, &["worktree", "add", "../later"]));
    assert!(!sb.root.join("later/node_modules").exists());

    let out = adding.resume();
    assert_eq!(text(&ok(&out).stderr), preparing("new"));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/fresh/i.js")), "fresh");
    assert_eq!(sb.status(&new), "");
    let out = finish_within(removing, std::time::Duration::from_secs(60));
    assert_eq!(
        (text(&ok(&out).stdout), text(&out.stderr)),
        (String::new(), String::new())
    );
    assert!(!wt.exists());
    assert!(!repo.join(".git/cowwt/leaving").exists());
}

/// 读取方迟迟不结束时移除不一直等：过了上限照常删除，读取方只是少带那份缓存。
#[test]
fn removal_does_not_wait_long_for_a_stalled_reader() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    unmerged(&sb, &wt);
    write(&wt.join("node_modules/fresh/i.js"), "fresh");

    let args = ["worktree", "add", "../new"];
    let adding = sb.pause_at(&repo, "git", &args, "add.caching");
    let started = std::time::Instant::now();
    let removing = sb.start(&repo, "git", &["worktree", "remove", "../wt"]);
    let out = finish_within(removing, std::time::Duration::from_secs(60));
    assert_eq!(
        (text(&ok(&out).stdout), text(&out.stderr)),
        (String::new(), String::new())
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "应当等过读取方"
    );
    assert!(!wt.exists());

    let out = adding.resume();
    assert_eq!(text(&ok(&out).stderr), preparing("new"));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("a.txt")), "alpha\n");
    assert!(!new.join("node_modules").exists());
    assert_eq!(sb.status(&new), "");
    assert!(!repo.join(".git/cowwt/leaving").exists());
}

/// 移交期间那个工作区还完好：这时开始的新建直接从它克隆，不等移交结束，也不空着手回去。
/// 基线此刻存在与否、占着它的是移交还是别的重建，都一样。
#[test]
fn creation_during_a_hand_over_clones_from_the_worktree() {
    let limit = std::time::Duration::from_secs(60);
    for case in ["first hand-over", "hand-over", "queued behind a refresh"] {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        if case != "first hand-over" {
            write(&repo.join("node_modules/old/i.js"), "old");
            ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
            std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
        }
        ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
        let wt = sb.root.join("wt");
        settle();
        write(&wt.join("node_modules/fresh/i.js"), "fresh");

        // 停在重建基线的途中：此时基线被独占着。
        let (busy, queued) = if case == "queued behind a refresh" {
            let args = ["baseline", "refresh", "--from", "../wt"];
            let busy = sb.pause_at(&repo, "cowwt", &args, "add.caching");
            let mut queued = sb.start(&repo, "cowwt", &["remove", "--warm", "../wt"]);
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(queued.try_wait().unwrap().is_none(), "{case}: 应当在排队");
            (busy, Some(queued))
        } else {
            let args = ["worktree", "remove", "../wt"];
            (sb.pause_at(&repo, "git", &args, "add.caching"), None)
        };
        let adding = sb.start(&repo, "git", &["worktree", "add", "../during"]);
        let out = finish_within(adding, limit);
        assert_eq!(text(&ok(&out).stderr), preparing("during"), "{case}");
        let during = sb.root.join("during");
        assert_eq!(
            read(&during.join("node_modules/fresh/i.js")),
            "fresh",
            "{case}"
        );
        assert_eq!(sb.status(&during), "", "{case}");

        ok(&busy.resume());
        if let Some(queued) = queued {
            ok(&finish_within(queued, limit));
        }
        assert!(!wt.exists(), "{case}");
        ok(&sb.git(&repo, &["worktree", "add", "../after"]));
        let after = sb.root.join("after");
        assert_eq!(
            read(&after.join("node_modules/fresh/i.js")),
            "fresh",
            "{case}"
        );
        assert_eq!(sb.status(&after), "", "{case}");
    }
}

/// 重建时来源里没有的缓存，现有基线里有就接着带上：各个工作区里都没有、只有基线带着时，
/// `baseline refresh` 不把它清空；被移除的工作区少了某一项时，移交也不把那一项丢掉。
#[test]
fn rebuilding_keeps_caches_the_source_does_not_have() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/old/i.js"), "old");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    let caches = || {
        let status = text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
        let has = |name: &str| status.contains(name);
        (has("node_modules"), has("target"))
    };

    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    assert_eq!(caches(), (true, false), "只有基线带着缓存");

    // 这个工作区删掉了依赖准备重装，但有新的构建产物。
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    settle();
    assert_eq!(read(&wt.join("node_modules/old/i.js")), "old");
    std::fs::remove_dir_all(wt.join("node_modules")).unwrap();
    write(&wt.join("target/debug/app"), "built");
    let out = sb.git(&repo, &["worktree", "remove", "../wt"]);
    assert_eq!(text(&ok(&out).stderr), "");
    assert!(!wt.exists());
    assert_eq!(caches(), (true, true), "移交");

    ok(&sb.git(&repo, &["worktree", "add", "../next"]));
    let next = sb.root.join("next");
    assert_eq!(read(&next.join("node_modules/old/i.js")), "old");
    assert_eq!(read(&next.join("target/debug/app")), "built");
    assert_eq!(sb.status(&next), "");

    // 在默认分支上已不被忽略的照旧不带：带过去会变成未跟踪文件。
    write(
        &repo.join(".gitignore"),
        "node_modules/\n.venv/\n.env\n.env.local\n.claude/\n",
    );
    sb.commit(&repo, "track target");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    assert_eq!(caches(), (true, false), "不再被忽略");
    ok(&sb.git(&repo, &["worktree", "add", "-b", "last", "../last"]));
    let last = sb.root.join("last");
    assert_eq!(read(&last.join("node_modules/old/i.js")), "old");
    assert!(!last.join("target").exists());
    assert_eq!(sb.status(&last), "");
}

/// 接着带上的旧缓存是照着上一代的源码构建的，而这一代的源码来自另一个工作区。两代之间
/// 改过的文件必须比旧产物新，否则靠修改时间判断新旧的构建工具（cargo、make）会把
/// 过期的产物当成最新的。
#[test]
fn sources_changed_since_a_kept_cache_was_built_are_newer_than_it() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    // 先在分支上改了源码……
    ok(&sb.git(&repo, &["worktree", "add", "-b", "feat", "../feat"]));
    let feat = sb.root.join("feat");
    write(&feat.join("a.txt"), "beta\n");
    sb.commit(&feat, "beta");
    // ……之后才在另一个仍是旧源码的工作区里构建，移除它时产物进了热基线。
    ok(&sb.git(&repo, &["worktree", "add", "../built"]));
    let built = sb.root.join("built");
    settle();
    write(&built.join("target/debug/app"), "built from alpha");
    ok(&sb.git(&repo, &["worktree", "remove", "../built"]));
    // 改动合入默认分支。那个分支的工作区里没有构建产物，但有更新的依赖。
    ok(&sb.native(&repo, &["merge", "-q", "--ff-only", "feat"]));
    settle();
    write(&feat.join("node_modules/dep/i.js"), "dep");
    let out = sb.git(&repo, &["worktree", "remove", "../feat"]);
    assert_eq!(text(&ok(&out).stderr), "");

    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("a.txt")), "beta\n");
    assert_eq!(read(&new.join("node_modules/dep/i.js")), "dep");
    assert_eq!(read(&new.join("target/debug/app")), "built from alpha");
    let modified = |rel: &str| new.join(rel).metadata().unwrap().modified().unwrap();
    assert!(
        modified("a.txt") > modified("target/debug/app"),
        "改过的源码不能比旧产物还旧"
    );
    assert_eq!(sb.status(&new), "");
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

/// `steps` 的全部排列中，满足“前者先于后者”的那些。
fn orders(steps: &[char], before: &[(char, char)]) -> Vec<Vec<char>> {
    fn extend(done: &[char], left: &[char], out: &mut Vec<Vec<char>>) {
        if left.is_empty() {
            out.push(done.to_vec());
        }
        for (i, step) in left.iter().enumerate() {
            let rest = [&left[..i], &left[i + 1..]].concat();
            extend(&[done, &[*step]].concat(), &rest, out);
        }
    }
    let mut out = Vec::new();
    extend(&[], steps, &mut out);
    out.retain(|order| {
        let at = |c: char| order.iter().position(|s| *s == c);
        before.iter().all(|(a, b)| at(*a) < at(*b))
    });
    out
}

/// 不论合并、构建与移除各个工作区的先后，也不论热基线重建过几次、构建时的提交落后多少：
/// 新工作区里与产物对不上的源码都比产物新。
#[test]
fn kept_caches_never_look_newer_than_changed_sources_in_any_order() {
    // m 合并 feat；b 在旧源码的工作区里构建；v、w、x 移除各个工作区。
    let steps = ['m', 'b', 'v', 'w', 'x'];
    let orders = orders(&steps, &[('b', 'v'), ('m', 'w'), ('m', 'x')]);
    assert_eq!(orders.len(), 20);
    let check = |order: &[char]| {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        for name in ["v", "w", "x"] {
            let path = format!("../{name}");
            ok(&sb.git(&repo, &["worktree", "add", "-b", name, &path]));
        }
        // 两个工作区很早就有新源码，其中没有构建产物，但各有新的依赖。
        write(&sb.root.join("w/a.txt"), "beta\n");
        sb.commit(&sb.root.join("w"), "beta");
        ok(&sb.native(&sb.root.join("x"), &["merge", "-q", "--ff-only", "w"]));
        settle();
        for step in order {
            match step {
                'm' => {
                    ok(&sb.native(&repo, &["merge", "-q", "--ff-only", "w"]));
                }
                'b' => write(&sb.root.join("v/target/debug/app"), "built from alpha"),
                name => {
                    let path = format!("../{name}");
                    if *name != 'v' {
                        let dep = format!("{name}/node_modules/{name}/i.js");
                        write(&sb.root.join(dep), "dep");
                    }
                    ok(&sb.cowwt(&repo, &["remove", "--warm", &path]));
                }
            }
            settle();
        }
        for name in ["first", "refreshed"] {
            ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}")]));
            let new = sb.root.join(name);
            assert_eq!(read(&new.join("a.txt")), "beta\n", "{order:?}");
            let built = new.join("target/debug/app");
            assert_eq!(read(&built), "built from alpha", "{order:?} {name}");
            let modified = |at: &std::path::Path| at.metadata().unwrap().modified().unwrap();
            assert!(
                modified(&new.join("a.txt")) > modified(&built),
                "{order:?} {name}: 改过的源码不能比旧产物还旧"
            );
            assert_eq!(sb.status(&new), "", "{order:?}");
            // 不让它当来源，下一次重建仍要靠现有的热基线。
            ok(&sb.native(
                &repo,
                &["worktree", "remove", "--force", &format!("../{name}")],
            ));
            ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
        }
    };
    std::thread::scope(|scope| {
        for part in orders.chunks(5) {
            scope.spawn(move || part.iter().for_each(|order| check(order)));
        }
    });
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

/// 带着缓存的目录在默认分支上改成了指向仓库外面的符号链接：不碰链接那一头的任何东西，
/// 其余的缓存照常带入，热基线也照常更新。
#[cfg(unix)]
#[test]
fn a_directory_that_became_a_symlink_is_not_followed() {
    use std::os::unix::fs::PermissionsExt;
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

    let outside = sb.root.join("outside");
    let theirs = outside.join("a.txt");
    write(&theirs, "theirs");
    std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::remove_dir_all(repo.join("packages/a")).unwrap();
    link(&outside, &repo.join("packages/a"));
    sb.commit(&repo, "link");
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    let look = || {
        use std::os::unix::fs::MetadataExt;
        let m = theirs.metadata().unwrap();
        // 状态变更时间也不能变：临时改过权限同样算碰过。
        (m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.mode())
    };
    let before = look();

    // 此时热基线还是旧的，里面有放不进来的那一份。
    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/old/i.js")), "old");
    assert_eq!(sb.status(&new), "");
    ok(&sb.native(&repo, &["worktree", "remove", "--force", "../new"]));

    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    let status = text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
    assert!(status.contains("node_modules"), "{status}");
    assert!(!status.contains("packages"), "{status}");
    assert_eq!(look(), before);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
}

/// 带着缓存的目录在目标里是子模块时，只跳过那一份：其余的照常带入，热基线照常更新，
/// 移除时照常移交。
#[test]
fn a_directory_that_became_a_submodule_only_loses_its_own_cache() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let inner = sb.repo("inner");
    write(&inner.join("s.txt"), "s");
    sb.commit(&inner, "inner");

    let repo = sb.repo("repo");
    write(&repo.join("packages/a/a.txt"), "a");
    write(&repo.join("packages/b/b.txt"), "b");
    sb.commit(&repo, "packages");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    write(&repo.join("node_modules/old/i.js"), "old");
    write(&repo.join("packages/a/node_modules/dep/i.js"), "dep");
    write(&repo.join("packages/b/node_modules/dep/i.js"), "dep");

    ok(&sb.native(&wt, &["rm", "-rq", "packages/a"]));
    let url = inner.to_str().unwrap();
    let allow = "protocol.file.allow=always";
    let add = ["-c", allow, "submodule", "add", "-q", url, "packages/a"];
    ok(&sb.native(&wt, &add));
    sb.commit(&wt, "submodule");

    // 其余的缓存都在，子模块的目录里什么也没有多出来。
    let check = |name: &str| {
        let new = sb.root.join(name);
        assert_eq!(read(&new.join("node_modules/old/i.js")), "old");
        assert_eq!(read(&new.join("packages/b/node_modules/dep/i.js")), "dep");
        assert_eq!(
            std::fs::read_dir(new.join("packages/a")).unwrap().count(),
            0
        );
        assert_eq!(sb.status(&new), "");
        ok(&sb.native(
            &repo,
            &["worktree", "remove", "--force", &format!("../{name}")],
        ));
    };
    // 没有热基线，来源是还停在普通目录的工作区。
    let from = |name: &str| {
        let at = format!("../{name}");
        ok(&sb.git(&repo, &["worktree", "add", "--detach", &at, "wt"]));
    };
    from("direct");
    check("direct");

    // 热基线是旧的，里面有放不进来的那一份。
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    let caches = || text(&ok(&sb.cowwt(&repo, &["baseline", "status"])).stdout);
    assert!(caches().contains("packages/a/node_modules"), "{}", caches());
    ok(&sb.native(&repo, &["merge", "-q", "--ff-only", "wt"]));
    for dir in [
        "node_modules",
        "packages/a/node_modules",
        "packages/b/node_modules",
    ] {
        let _ = std::fs::remove_dir_all(repo.join(dir));
    }
    from("stale");
    check("stale");

    // 移除时移交：新的缓存进得去，旧的除了那一份都接着带上。
    ok(&sb.git(&repo, &["worktree", "add", "../last"]));
    let last = sb.root.join("last");
    write(&last.join("packages/b/node_modules/fresh/i.js"), "fresh");
    ok(&sb.cowwt(&repo, &["remove", "--warm", "../last"]));
    assert!(!last.exists());
    let now = caches();
    assert!(!now.contains("packages/a"), "{now}");
    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
    from("fresh");
    let fresh = sb.root.join("fresh/packages/b/node_modules/fresh/i.js");
    assert_eq!(read(&fresh), "fresh");
    check("fresh");
}

/// 移除被打断后，用户删掉残留的目录、按 git 的提示用 `add -f` 在原处重建：登记名没变，
/// 却是另一个完好的工作区，上一次留下的标记对它不算数。
#[test]
fn a_worktree_created_again_under_the_same_name_is_a_source_again() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    unmerged(&sb, &wt);
    write(&wt.join("node_modules/fresh/i.js"), "fresh");

    let args = ["worktree", "remove", "../wt"];
    sb.pause_at(&repo, "git", &args, "remove.leaving").kill();
    let leaving = repo.join(".git/cowwt/leaving");
    assert!(leaving.join("wt.lock").exists());
    std::fs::remove_dir_all(&wt).unwrap();
    ok(&sb.git(&repo, &["worktree", "add", "-f", "../wt", "wt"]));
    assert!(repo.join(".git/worktrees/wt").exists(), "登记名应当没变");
    write(&wt.join("node_modules/again/i.js"), "again");

    ok(&sb.git(&repo, &["worktree", "add", "../new"]));
    let new = sb.root.join("new");
    assert_eq!(read(&new.join("node_modules/again/i.js")), "again");
    assert_eq!(sb.status(&new), "");
    assert!(!leaving.exists());

    let out = sb.git(&repo, &["worktree", "remove", "--force", "../wt"]);
    assert_eq!(text(&ok(&out).stderr), "");
    assert!(!wt.exists());
    assert!(!leaving.exists());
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
        let registering = cowwt_core::lock::FileLock::exclusive(&lock).unwrap();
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
