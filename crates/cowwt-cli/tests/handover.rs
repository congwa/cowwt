//! 新建、移交、重建、清理与移除同时进行。用暂停点控制时机，不依赖机器快慢。

mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(60);
/// 开发服务器隔多久写一次文件。来源只要有过一次变化就看得出来，写得再快只会拖慢别的用例。
const WRITES_EVERY: Duration = Duration::from_millis(20);
/// 新建经过的暂停点，依次是观察、列出、克隆缓存、确认。
const CAPTURING: [&str; 4] = [
    "observed",
    "capture.listed",
    "capture.cloned",
    "capture.confirming",
];

/// 不能写时复制的卷上没有热基线，也不从别的工作区带入缓存。
fn sandbox() -> Option<Sandbox> {
    let sb = Sandbox::new();
    sb.supports_cow().then_some(sb)
}

/// 占用磁盘最多的几个用例轮流进行。它们同时运行时，慢机器上别的用例连着几十秒都到不了
/// 暂停点，看起来像是卡住了。
fn alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn quiet(out: &Output) {
    let said = (text(&ok(out).stdout), text(&out.stderr));
    assert_eq!(said, (String::new(), String::new()));
}

/// 主工作区带着 `node_modules`，据此建立热基线，然后从主工作区删掉。
fn repo_with_baseline(sb: &Sandbox) -> PathBuf {
    let repo = sb.repo("repo");
    cache(&repo, "node_modules", "baseline");
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), ["node_modules"]);
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    repo
}

/// 有一个没有合并的提交，移除时不会移交。
fn unmerged(sb: &Sandbox, wt: &Path) {
    write(&wt.join("b.txt"), "b");
    sb.commit(wt, "ahead");
}

/// 主工作区有一个新提交，重建热基线时一定会切换。
fn new_commit(sb: &Sandbox, repo: &Path) {
    write(&repo.join("new.txt"), "new");
    sb.commit(repo, "new");
}

#[test]
fn creation_during_a_rebuild_uses_the_current_generation() {
    let Some(sb) = sandbox() else { return };
    let repo = repo_with_baseline(&sb);
    new_commit(&sb, &repo);
    let args = ["baseline", "refresh"];
    let mut run = sb.pause_at(&repo, "cowwt", &args, "capture.listed");
    for (i, point) in ["capture.cloned", "baseline.switching"].iter().enumerate() {
        let name = format!("wt{i}");
        let args = ["worktree", "add", &format!("../{name}")];
        let adding = sb.start(&repo, "git", &args);
        ok(&finish_within(adding, LIMIT));
        let wt = sb.root.join(name);
        assert_eq!(from(&wt, "node_modules").as_deref(), Some("baseline"));
        // 下一次仍只有热基线带着缓存。
        std::fs::remove_dir_all(wt.join("node_modules")).unwrap();
        run = run.until(point);
    }
    ok(&run.resume());
    assert_eq!(sb.kept(&repo), ["node_modules"]);
    assert!(sb.old_generations(&repo).is_empty());
}

/// 读取方持有的一代在热基线切换之后仍然保留，读取方不必重来；放开之后就能清理。
#[test]
fn a_generation_being_read_outlives_the_switch() {
    for clears in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        new_commit(&sb, &repo);
        let args = ["worktree", "add", "../wt"];
        let reading = sb.pause_at(&repo, "git", &args, "capture.listed");
        if clears {
            let said = sb.baseline(&repo, &["clear"]);
            assert!(said.contains("还有 1 代"), "{said}");
        } else {
            sb.baseline(&repo, &["refresh"]);
        }
        assert_eq!(sb.old_generations(&repo).len(), 2, "目录与 .pin");
        ok(&reading.resume_avoiding("observed"));
        let wt = sb.root.join("wt");
        // 记录已被删除时不能确认这一代没有被 0.2.0 清理过，所以不要它的缓存。
        let expected = (!clears).then_some("baseline");
        assert_eq!(from(&wt, "node_modules").as_deref(), expected);
        assert_eq!(wt.join("node_modules").exists(), !clears);
        assert_eq!(sb.status(&wt), "");
        ok(&sb.git(&repo, &["worktree", "prune"]));
        assert!(sb.old_generations(&repo).is_empty());
    }
}

/// 正在读取的热基线被 `clear`：不使用这一代的缓存，改从别的带着缓存的来源带入。
#[test]
fn a_cleared_baseline_makes_way_for_other_sources() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    for name in ["node_modules", "target"] {
        cache(&repo, name, "baseline");
    }
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), ["node_modules", "target"]);
    std::fs::remove_dir_all(repo.join("target")).unwrap();
    // 热基线多一项，所以会先选它。
    cache(&repo, "node_modules", "main");
    let args = ["worktree", "add", "../wt"];
    let reading = sb.pause_at(&repo, "git", &args, "capture.listed");
    let said = sb.baseline(&repo, &["clear"]);
    assert!(said.contains("还有 1 代"), "没有在读热基线: {said}");
    ok(&reading.resume());
    let wt = sb.root.join("wt");
    assert_eq!(from(&wt, "node_modules").as_deref(), Some("main"));
    assert_eq!(read(&wt.join("node_modules/dep/i.js")), "main");
    assert!(!wt.join("target").exists());
    assert_eq!(sb.status(&wt), "");
}

/// 采集期间来源被移除，热基线带着缓存：换用热基线，不会带入残缺的内容。
#[test]
fn the_source_disappears_while_it_is_captured() {
    let _turn = alone();
    for point in CAPTURING {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        let wt = sb.add(&repo, "wt");
        // 比热基线多一项，所以会先选它。
        cache(&wt, "target", "worktree");
        let args = ["worktree", "add", "../new"];
        let run = sb.pause_at(&repo, "git", &args, point);
        quiet(&sb.cowwt(&repo, &["remove", "--no-warm", "../wt"]));
        assert!(!wt.exists());
        ok(&run.resume());
        let new = sb.root.join("new");
        let got = from(&new, "node_modules");
        assert_eq!(got.as_deref(), Some("baseline"), "{point}");
        assert!(!new.join("target").exists(), "{point}");
        assert_eq!(sb.status(&new), "");
    }
}

/// 来源消失、又没有别的来源带着缓存时，已经采集的源码留着用，不重新检出。
#[test]
fn captured_sources_survive_their_worktree() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    unmerged(&sb, &wt);
    cache(&wt, "node_modules", "worktree");
    let args = ["worktree", "add", "../new"];
    let run = sb.pause_at(&repo, "git", &args, "capture.confirming");
    quiet(&sb.git(&repo, &["worktree", "remove", "../wt"]));
    ok(&run.resume_avoiding("capture.listed"));
    let new = sb.root.join("new");
    assert!(!new.join("node_modules").exists());
    let file = "src/m1/f1.txt";
    assert!(sb.cloned(&repo.join(file), &new.join(file)));
    assert_eq!(sb.status(&new), "");
}

/// 采集结束之后，副本就与来源无关了。
#[test]
fn a_finished_capture_does_not_need_the_source() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    unmerged(&sb, &wt);
    cache(&wt, "node_modules", "worktree");
    let args = ["worktree", "add", "../new"];
    let run = sb.pause_at(&repo, "git", &args, "add.indexing");
    quiet(&sb.git(&repo, &["worktree", "remove", "../wt"]));
    ok(&run.resume());
    let new = sb.root.join("new");
    assert_eq!(from(&new, "node_modules").as_deref(), Some("worktree"));
    assert_eq!(sb.status(&new), "");
}

#[test]
fn two_sources_disappear_one_after_the_other() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    for name in ["one", "two"] {
        let wt = sb.add(&repo, name);
        unmerged(&sb, &wt);
        cache(&wt, "node_modules", name);
    }
    let args = ["worktree", "add", "../new"];
    let run = sb.pause_at(&repo, "git", &args, "capture.cloned");
    quiet(&sb.git(&repo, &["worktree", "remove", "../one"]));
    // 第二个也停在同一处之后再移除。
    let run = run.until("capture.listed");
    quiet(&sb.git(&repo, &["worktree", "remove", "../two"]));
    ok(&run.resume());
    let new = sb.root.join("new");
    assert!(!new.join("node_modules").exists());
    assert_eq!(read(&new.join("a.txt")), "alpha\n");
    assert_eq!(sb.status(&new), "");
}

/// 主工作区的开发服务器一直在写 `.next`。
#[test]
fn a_cache_that_is_being_written() {
    let _turn = alone();
    // 热基线带着哪几项，以及写入从何时开始。
    for (kept, starts_late) in [
        (&[".next", "node_modules"][..], false),
        (&[".next", "node_modules"], true),
        (&["node_modules"], false),
    ] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(".gitignore"), "node_modules/\n.next/\n");
        sb.commit(&repo, "ignore");
        for name in kept {
            cache(&repo, name, "baseline");
        }
        sb.baseline(&repo, &["refresh"]);
        assert_eq!(sb.kept(&repo), kept);
        // 热基线落后几个提交，内容相同时会选主工作区。
        new_commit(&sb, &repo);
        for name in [".next", "node_modules"] {
            cache(&repo, name, "main");
        }
        let running = std::sync::atomic::AtomicBool::new(true);
        let serve = || {
            for i in 0.. {
                if !running.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                write(&repo.join(format!(".next/server/{}.js", i % 50)), "x");
                std::thread::sleep(WRITES_EVERY);
            }
        };
        std::thread::scope(|scope| {
            let args = ["worktree", "add", "../new"];
            let out = if starts_late {
                let run = sb.pause_at(&repo, "git", &args, "capture.cloned");
                scope.spawn(serve);
                while !repo.join(".next/server").exists() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                run.resume()
            } else {
                scope.spawn(serve);
                while !repo.join(".next/server").exists() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                sb.git(&repo, &args)
            };
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            assert!(!text(&ok(&out).stderr).contains("警告"));
        });
        let new = sb.root.join("new");
        let got = |name: &str| from(&new, name);
        if kept.len() == 2 {
            assert_eq!(got("node_modules").as_deref(), Some("baseline"));
            assert_eq!(got(".next").as_deref(), Some("baseline"));
        } else {
            assert!(got("node_modules").is_some());
        }
        assert_eq!(sb.status(&new), "");
    }
}

/// 来源在采集的任一时刻改了源码并完成构建：产物不比内容不同的源文件晚。
#[test]
fn a_build_that_finishes_during_the_capture() {
    let _turn = alone();
    // 改动早在新建之前就已保存，或者在途中才保存。
    for saved_before in [true, false] {
        for (command, point) in [("add", CAPTURING), ("refresh", CAPTURING)]
            .iter()
            .flat_map(|(c, all)| all.map(|p| (*c, p)))
        {
            let Some(sb) = sandbox() else { return };
            let what = format!("{command} {point} {saved_before}");
            let repo = sb.repo("repo");
            write(&repo.join("node_modules/dep/version"), "1");
            build(&repo, "target");
            let edit = || write(&repo.join("a.txt"), "beta\n");
            if saved_before {
                edit();
            }
            settle();
            let run = match command {
                "add" => sb.pause_at(&repo, "git", &["worktree", "add", "../new"], point),
                _ => sb.pause_at(&repo, "cowwt", &["baseline", "refresh"], point),
            };
            if !saved_before {
                edit();
            }
            settle();
            build(&repo, "target");
            let out = run.resume();
            if command == "add" {
                ok(&out);
                let new = sb.root.join("new");
                check_products(&new, &what);
                assert_eq!(read(&new.join("a.txt")), "alpha\n", "{what}");
                assert_eq!(sb.status(&new), "", "{what}");
            } else if let Some(tree) = sb.kept_tree(&repo) {
                check_products(&tree, &what);
            }
        }
    }
}

/// 构建早已完成，来源的改动没有提交：缓存照常带入，改动过的源文件由 git 写出，比产物晚。
#[test]
fn caches_built_from_uncommitted_changes() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join("a.txt"), "beta\n");
    build(&repo, "target");
    aged(&repo.join("target"), 60);
    let new = sb.add(&repo, "new");
    assert!(new.join("target/out").exists());
    assert_eq!(read(&new.join("a.txt")), "alpha\n");
    check_products(&new, "uncommitted");
}

/// 重建途中某一项变化了，没能带入：留着当前一代，不换成少了它的。
#[test]
fn a_rebuild_that_loses_a_cache_keeps_the_current_generation() {
    let Some(sb) = sandbox() else { return };
    let repo = repo_with_baseline(&sb);
    let kept = sb.kept_tree(&repo);
    for (args, is_quiet) in [
        (&["worktree", "remove", "../auto"][..], true),
        (&["remove", "--warm", "../asked"], false),
        (&["baseline", "refresh", "--from", "../named"], false),
    ] {
        let name = &args.last().unwrap()[3..];
        let wt = sb.add(&repo, name);
        install(&wt, "node_modules", name);
        let program = if is_quiet { "git" } else { "cowwt" };
        let run = sb.pause_at(&repo, program, args, "capture.cloned");
        write(&wt.join("node_modules/dep/i.js"), "changed");
        // 热基线带着它，所以不在这里再克隆一次。
        let out = run.resume_avoiding("capture.recloned");
        if is_quiet {
            quiet(&out);
            assert!(!wt.exists());
        } else {
            assert_eq!(out.status.code(), Some(1), "{name}");
            let said = text(&out.stderr);
            assert!(said.contains("保留现有的热基线"), "{said}");
            assert!(wt.exists());
        }
        assert_eq!(sb.kept_tree(&repo), kept, "{name}");
        assert_eq!(
            from(kept.as_ref().unwrap(), "node_modules").unwrap(),
            "baseline"
        );
        ok(&sb.git(&repo, &["worktree", "prune"]));
        assert!(sb.old_generations(&repo).is_empty());
    }
}

/// 采集途中重装了依赖，又用新依赖重新构建：不会把旧依赖与新产物带到一起。
#[test]
fn dependencies_and_products_are_never_mixed() {
    for point in ["capture.listed", "capture.cloned", "capture.confirming"] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join("node_modules/dep/version"), "1");
        settle();
        build(&repo, "target");
        let run = sb.pause_at(&repo, "git", &["worktree", "add", "../new"], point);
        std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
        write(&repo.join("node_modules/dep/version"), "2");
        settle();
        build(&repo, "target");
        ok(&run.resume());
        let new = sb.root.join("new");
        check_products(&new, point);
        assert_eq!(sb.status(&new), "");
    }
}

/// 原生 git 检出之后才补上缓存：检出之后来源改了源码并构建，那样的产物不带入。
#[test]
fn filling_ignores_products_made_after_the_checkout() {
    for has_baseline in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        cache(&repo, "node_modules", "baseline");
        build(&repo, "target");
        aged(&repo.join("target"), 60);
        if has_baseline {
            sb.baseline(&repo, &["refresh"]);
        }
        ok(&sb.native(&repo, &["worktree", "add", "../wt"]));
        let wt = sb.root.join("wt");
        settle();
        write(&repo.join("a.txt"), "beta\n");
        settle();
        build(&repo, "target");
        ok(&sb.cowwt(&wt, &["hook", "cursor"]));
        check_products(&wt, "fill");
        assert!(wt.join("node_modules").exists());
        assert_eq!(wt.join("target").exists(), has_baseline);
        assert_eq!(sb.status(&wt), "");
    }
}

/// 移交的来源在移交期间还完好，移交结束时热基线已经换好：任何时刻新建都带着缓存。
#[test]
fn creation_around_a_hand_over_always_finds_caches() {
    let points = [
        "capture.listed",
        "capture.confirming",
        "baseline.switching",
        "remove.marked",
    ];
    for point in points {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        let wt = sb.add(&repo, "wt");
        cache(&wt, "node_modules", "worktree");
        let args = ["worktree", "remove", "../wt"];
        let removing = sb.pause_at(&repo, "git", &args, point);
        let adding = sb.start(&repo, "git", &["worktree", "add", "../new"]);
        ok(&finish_within(adding, LIMIT));
        let new = sb.root.join("new");
        let got = from(&new, "node_modules");
        assert_eq!(got.as_deref(), Some("worktree"), "{point}");
        assert_eq!(sb.status(&new), "");
        quiet(&removing.resume());
        assert!(!wt.exists());
        assert_eq!(sb.kept(&repo), ["node_modules"]);
    }
}

/// 清理不占用重建锁：别的命令在清理时，移交照常进行；别的命令在重建时，清理照常进行，
/// 只放过它正在建立的那一代。
#[test]
fn cleaning_and_rebuilding_do_not_block_each_other() {
    let Some(sb) = sandbox() else { return };
    let repo = repo_with_baseline(&sb);
    // 让一代留到以后清理。
    let leave_one = |name: &str| {
        write(&repo.join(name), name);
        sb.commit(&repo, name);
        let args = ["worktree", "add", &format!("../{name}")];
        let reading = sb.pause_at(&repo, "git", &args, "capture.listed");
        sb.baseline(&repo, &["refresh"]);
        ok(&reading.resume());
        assert_eq!(sb.old_generations(&repo).len(), 2);
        sb.root.join(name)
    };

    let first = leave_one("first");
    install(&first, "node_modules", "first");
    let args = ["worktree", "prune"];
    let cleaning = sb.pause_at(&repo, "git", &args, "baseline.cleaning");
    let removing = sb.start(&repo, "git", &["worktree", "remove", "../first"]);
    quiet(&finish_within(removing, LIMIT));
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, "node_modules").as_deref(), Some("first"));
    ok(&cleaning.resume());
    assert!(sb.old_generations(&repo).is_empty());

    let second = leave_one("second");
    let old = sb.old_generations(&repo);
    install(&second, "node_modules", "second");
    let args = ["worktree", "remove", "../second"];
    let removing = sb.pause_at(&repo, "git", &args, "baseline.switching");
    ok(&sb.git(&repo, &["worktree", "prune"]));
    let left = sb.old_generations(&repo);
    assert_eq!(left.len(), 2, "只剩正在建立的一代: {left:?}");
    assert!(left.iter().all(|name| !old.contains(name)));
    quiet(&removing.resume());
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, "node_modules").as_deref(), Some("second"));
    assert!(sb.old_generations(&repo).is_empty());
}

#[test]
fn a_killed_cleaning_is_finished_by_the_next_one() {
    for (point, left) in [("baseline.cleaning", 2), ("baseline.cleaned-tree", 1)] {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        new_commit(&sb, &repo);
        let args = ["baseline", "refresh"];
        sb.pause_at(&repo, "cowwt", &args, point).kill();
        assert_eq!(sb.old_generations(&repo).len(), left, "{point}");
        assert_eq!(sb.kept(&repo), ["node_modules"]);
        ok(&sb.git(&repo, &["worktree", "prune"]));
        assert!(sb.old_generations(&repo).is_empty(), "{point}");
    }
}

#[test]
fn a_killed_rebuild_leaves_the_current_generation_usable() {
    let points = [
        "observed",
        "capture.listed",
        "capture.cloned",
        "capture.confirming",
        "baseline.switching",
        "baseline.cleaning",
    ];
    for point in points {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        new_commit(&sb, &repo);
        let args = ["baseline", "refresh"];
        sb.pause_at(&repo, "cowwt", &args, point).kill();
        let new = sb.add(&repo, "new");
        let got = from(&new, "node_modules");
        assert_eq!(got.as_deref(), Some("baseline"), "{point}");
        // 新建不清理，免得变慢；移除会清理。
        ok(&sb.git(&repo, &["worktree", "remove", "--force", "../new"]));
        assert!(sb.old_generations(&repo).is_empty(), "{point}");
        assert_eq!(sb.kept(&repo), ["node_modules"], "{point}");
    }
}

/// 移除被强制终止后，那个工作区可能已经删到一半：不再作为来源，直到再次移除它。
#[test]
fn a_killed_removal_never_feeds_a_new_worktree() {
    let points = [
        "capture.cloned",
        "baseline.switching",
        "baseline.cleaning",
        "remove.marked",
    ];
    for point in points {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        let wt = sb.add(&repo, "wt");
        install(&wt, "node_modules", "worktree");
        let args = ["worktree", "remove", "../wt"];
        sb.pause_at(&repo, "git", &args, point).kill();
        assert!(wt.exists());
        let is_marked = point == "remove.marked";
        assert_eq!(marks(&repo, "wt"), usize::from(is_marked), "{point}");
        if is_marked {
            // git 已经删掉了一部分。
            std::fs::remove_file(wt.join("node_modules/dep/i.js")).unwrap();
            std::fs::remove_file(wt.join("a.txt")).unwrap();
        }
        let new = sb.add(&repo, "new");
        assert!(new.join("node_modules/dep/i.js").exists(), "{point}");
        assert_eq!(sb.status(&new), "", "{point}");
        let args = ["worktree", "remove", "--force", "../wt"];
        quiet(&sb.git(&repo, &args));
        assert!(!wt.exists());
        assert!(sb.old_generations(&repo).is_empty(), "{point}");
    }
}

/// 一个来源里只有它带着缓存；有没有被选中看得出来。
fn repo_with_one_source(sb: &Sandbox) -> (PathBuf, PathBuf) {
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    unmerged(sb, &wt);
    cache(&wt, "node_modules", "worktree");
    (repo, wt)
}

#[track_caller]
fn assert_source(sb: &Sandbox, repo: &Path, name: &str, is_source: bool) {
    let new = sb.add(repo, name);
    assert_eq!(new.join("node_modules").exists(), is_source, "{name}");
    assert_eq!(sb.status(&new), "");
    let args = ["worktree", "remove", "--force", &format!("../{name}")];
    ok(&sb.native(repo, &args));
}

/// 建立标记之后 git 才发现不能移除：标记撤掉，仍可作为来源。
#[test]
fn a_refused_removal_leaves_no_mark() {
    let Some(sb) = sandbox() else { return };
    let (repo, wt) = repo_with_one_source(&sb);
    let args = ["worktree", "remove", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "remove.marked");
    assert_eq!(marks(&repo, "wt"), 1);
    assert_source(&sb, &repo, "during", false);
    write(&wt.join("mine.txt"), "mine");
    let out = run.resume();
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(marks(&repo, "wt"), 0);
    assert_source(&sb, &repo, "after", true);
}

/// 两个移除各有各的标记：一个被拒绝，另一个删到一半被终止，工作区仍不能作为来源。
#[test]
fn marks_belong_to_the_command_that_made_them() {
    let Some(sb) = sandbox() else { return };
    let (repo, wt) = repo_with_one_source(&sb);
    let args = ["worktree", "remove", "../wt"];
    let refused = sb.pause_at(&repo, "git", &args, "remove.marked");
    let killed = sb.pause_at(&repo, "git", &args, "remove.marked");
    assert_eq!(marks(&repo, "wt"), 2);
    write(&wt.join("mine.txt"), "mine");
    assert_eq!(refused.resume().status.code(), Some(128));
    killed.kill();
    assert_eq!(marks(&repo, "wt"), 1);
    assert_source(&sb, &repo, "new", false);

    // 再次移除又被拒绝，上一次留下的标记不动。
    assert_eq!(sb.git(&repo, &args).status.code(), Some(128));
    assert_eq!(marks(&repo, "wt"), 1);
    assert_source(&sb, &repo, "again", false);
}

/// 别的命令清理遗留内容时不动标记；目录被手动删除、用 `add -f` 在原处重建之后，
/// 是另一个完好的工作区，没有标记。
#[test]
fn a_worktree_created_again_in_place_is_a_source_again() {
    let Some(sb) = sandbox() else { return };
    let (repo, wt) = repo_with_one_source(&sb);
    let args = ["worktree", "remove", "../wt"];
    sb.pause_at(&repo, "git", &args, "remove.marked").kill();
    sb.add(&repo, "other");
    ok(&sb.git(&repo, &["worktree", "remove", "--force", "../other"]));
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert_eq!(marks(&repo, "wt"), 1);

    std::fs::remove_dir_all(&wt).unwrap();
    ok(&sb.git(&repo, &["worktree", "add", "-f", "../wt", "wt"]));
    assert_eq!(marks(&repo, "wt"), 0);
    cache(&wt, "node_modules", "again");
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, "node_modules").as_deref(), Some("again"));
}

/// git 对登记与标记的处理。cowwt 依赖它，所以在每个平台上都要核对一遍。
#[test]
fn git_removes_the_registration_with_everything_in_it() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let registration = repo.join(".git/worktrees/wt");
    let mark = registration.join("cowwt-removing.test");
    let wt = sb.root.join("wt");
    let add = || {
        ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
        write(&mark, "");
    };
    let remove = |code: i32| {
        let out = sb.native(&repo, &["worktree", "remove", "../wt"]);
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    };
    add();
    remove(0);
    assert!(!registration.exists());

    add();
    write(&wt.join("mine.txt"), "mine");
    remove(128);
    assert!(mark.exists());
    std::fs::remove_file(wt.join("mine.txt")).unwrap();
    ok(&sb.native(&repo, &["worktree", "lock", "../wt"]));
    remove(128);
    assert!(mark.exists());
    ok(&sb.native(&repo, &["worktree", "unlock", "../wt"]));

    // 目录被手动删除之后在原处重建，登记是新的。
    std::fs::remove_dir_all(&wt).unwrap();
    let args = ["worktree", "add", "-f", "--detach", "../wt"];
    ok(&sb.native(&repo, &args));
    assert!(registration.exists() && !mark.exists());
    remove(0);

    // 删到一半因权限失败，登记照样消失。root 不受权限限制。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        add();
        let shut = wt.join("src");
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&shut, mode).unwrap();
        };
        allow(0o500);
        // SAFETY: 只查询当前用户。
        if unsafe { libc::geteuid() } != 0 {
            let out = sb.native(&repo, &["worktree", "remove", "../wt"]);
            // 退出码随版本不同，但不会与“拒绝移除”混淆。
            assert!(!matches!(out.status.code(), None | Some(0 | 128 | 129)));
            assert!(!registration.exists());
        }
        allow(0o700);
    }
}

/// 删到一半被强制终止：登记与标记都还在。
#[cfg(unix)]
#[test]
fn git_killed_halfway_keeps_the_registration() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    let wt = sb.root.join("wt");
    let mark = repo.join(".git/worktrees/wt/cowwt-removing.test");
    write(&mark, "");
    for i in 0..20_000 {
        let dir = wt.join(format!("node_modules/{}", i / 1000));
        if i % 1000 == 0 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(dir.join(i.to_string()), "").unwrap();
    }
    let count = || {
        let dirs = std::fs::read_dir(wt.join("node_modules")).into_iter();
        dirs.flatten().flatten().count()
    };
    let mut cmd = std::process::Command::new(cowwt_git_shim::find_real_git().unwrap());
    sb.env(&mut cmd, &repo);
    cmd.env("COWWT_BYPASS", "1");
    let args = ["worktree", "remove", "../wt"];
    let mut child = cmd.args(args).spawn().unwrap();
    while count() == 20 && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_micros(200));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(wt.exists(), "来不及终止");
    assert!(mark.exists());
}

/// 同时移除多个已合并的工作区：谁也不排队，最后仍有一代完整的热基线。
#[test]
fn many_removals_at_once() {
    let _turn = alone();
    let Some(sb) = sandbox() else { return };
    let repo = repo_with_baseline(&sb);
    let names: Vec<String> = (0..6).map(|i| format!("wt{i}")).collect();
    for name in &names {
        let wt = sb.add(&repo, name);
        install(&wt, "node_modules", name);
    }
    // 先占住重建锁，其余的只能跳过移交。
    let args = ["worktree", "remove", "../wt0"];
    let busy = sb.pause_at(&repo, "git", &args, "capture.listed");
    let rest: Vec<_> = names[1..]
        .iter()
        .map(|name| {
            let args = ["worktree", "remove", &format!("../{name}")];
            sb.start(&repo, "git", &args)
        })
        .collect();
    for child in rest {
        quiet(&finish_within(child, LIMIT));
    }
    quiet(&busy.resume());
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, "node_modules").as_deref(), Some("wt0"));
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, "node_modules").as_deref(), Some("wt0"));
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert!(sb.old_generations(&repo).is_empty());
}

/// 明确要求移交的愿意排队。
#[test]
fn an_explicit_hand_over_waits_for_its_turn() {
    let Some(sb) = sandbox() else { return };
    let repo = repo_with_baseline(&sb);
    for name in ["one", "two"] {
        let wt = sb.add(&repo, name);
        install(&wt, "node_modules", name);
    }
    let args = ["baseline", "refresh", "--from", "../one"];
    let busy = sb.pause_at(&repo, "cowwt", &args, "capture.listed");
    let mut asked = sb.start(&repo, "cowwt", &["remove", "--warm", "../two"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(asked.try_wait().unwrap().is_none(), "应当在等待");
    assert!(sb.root.join("two").exists());
    ok(&busy.resume());
    ok(&finish_within(asked, LIMIT));
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, "node_modules").as_deref(), Some("two"));
}

/// 释放叠加挂载失败时不移除，标记也撤掉。需要没有 reflink 的卷和 fuse-overlayfs。
#[cfg(target_os = "linux")]
#[test]
fn a_mount_in_use_leaves_no_mark() {
    let sb = Sandbox::new();
    if sb.supports_cow() || !cowwt_core::fs::overlay::available() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".cowwt.local.toml"), "fallback = \"overlay\"\n");
    write(&repo.join("node_modules/p/i.js"), "shared");
    sb.baseline(&repo, &["refresh"]);
    let wt = sb.add(&repo, "wt");
    // 仍被挂载引用的一代，在换了新的一代之后也要留着。
    new_commit(&sb, &repo);
    sb.baseline(&repo, &["refresh"]);
    assert!(!sb.old_generations(&repo).is_empty());
    assert_eq!(read(&wt.join("node_modules/p/i.js")), "shared");

    let using = std::fs::File::open(wt.join("node_modules/p/i.js")).unwrap();
    let out = sb.git(&repo, &["worktree", "remove", "../wt"]);
    assert!(!out.status.success());
    assert!(wt.exists());
    assert_eq!(marks(&repo, "wt"), 0);
    drop(using);
    quiet(&sb.git(&repo, &["worktree", "remove", "../wt"]));
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert!(sb.old_generations(&repo).is_empty());
}
