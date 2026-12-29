//! 从哪个来源带入缓存，热基线什么时候更新。

mod common;
use common::*;
use std::path::{Path, PathBuf};

const LOCK: &str = "package-lock.json";
const DEPS: &str = "node_modules";

fn sandbox() -> Option<Sandbox> {
    let sb = Sandbox::new();
    sb.supports_cow().then_some(sb)
}

/// 按当前的锁文件安装依赖，相当于 `npm ci`。
fn npm_ci(dir: &Path) {
    settle();
    install(dir, DEPS, read(&dir.join(LOCK)).trim());
}

/// 升级依赖：改写锁文件并安装。
fn upgrade(dir: &Path, version: &str) {
    write(&dir.join(LOCK), &format!("{version}\n"));
    npm_ci(dir);
}

/// 锁文件与依赖都是 `1`，依赖装好已有一段时间。
fn node_repo(sb: &Sandbox) -> PathBuf {
    let repo = sb.repo("repo");
    write(&repo.join(".gitignore"), "node_modules/\n.next/\n");
    upgrade(&repo, "1");
    sb.commit(&repo, "deps 1");
    aged(&repo.join(DEPS), 600);
    aged(&repo.join(LOCK), 600);
    repo
}

/// 把工作区 `wt` 的改动提交并合入主工作区。
fn merge(sb: &Sandbox, repo: &Path, wt: &Path) {
    sb.commit(wt, "work");
    let branch = wt.file_name().unwrap().to_str().unwrap();
    ok(&sb.native(repo, &["merge", "-q", "--no-edit", branch]));
    settle();
}

/// 移除 `wt`，返回热基线是否换了一代。
fn switches(sb: &Sandbox, repo: &Path, wt: &Path) -> bool {
    let before = sb.kept_tree(repo);
    let at = wt.to_str().unwrap();
    let out = sb.git(repo, &["worktree", "remove", at]);
    let said = (text(&ok(&out).stdout), text(&out.stderr));
    assert_eq!(said, (String::new(), String::new()));
    assert!(!wt.exists());
    sb.kept_tree(repo) != before
}

/// 热基线与接着新建的工作区带着的依赖。
fn deps(sb: &Sandbox, repo: &Path) -> (Option<String>, Option<String>) {
    let kept = sb.kept_tree(repo).and_then(|tree| from(&tree, DEPS));
    let new = sb.add(repo, "probe");
    let got = from(&new, DEPS);
    assert_eq!(sb.status(&new), "");
    let args = ["worktree", "remove", "--force", "../probe"];
    ok(&sb.native(repo, &args));
    ok(&sb.native(repo, &["branch", "-qD", "probe"]));
    (kept, got)
}

fn both(version: &str) -> (Option<String>, Option<String>) {
    (Some(version.into()), Some(version.into()))
}

/// 空目录算缺少；少了几个包的照常换过去，不混入上一代的内容。
#[test]
fn a_hand_over_of_incomplete_caches() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/extra/i.js"), "extra");
    write(&repo.join("node_modules/dep/i.js"), "dep");
    aged(&repo.join(DEPS), 60);
    sb.baseline(&repo, &["refresh"]);

    let empty = sb.add(&repo, "empty");
    std::fs::remove_dir_all(empty.join(DEPS)).unwrap();
    std::fs::create_dir(empty.join(DEPS)).unwrap();
    write(&empty.join("target/debug/app"), "built");
    assert!(!switches(&sb, &repo, &empty));
    assert_eq!(sb.kept(&repo), [DEPS]);

    let fewer = sb.add(&repo, "fewer");
    std::fs::remove_dir_all(fewer.join("node_modules/extra")).unwrap();
    assert!(switches(&sb, &repo, &fewer));
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    let new = sb.add(&repo, "new");
    assert_eq!(read(&new.join("node_modules/dep/i.js")), "dep");
    assert!(!new.join("node_modules/extra").exists());
}

#[test]
fn empty_directories_are_not_caches() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    cache(&wt, DEPS, "worktree");
    for name in [DEPS, "target"] {
        std::fs::create_dir(repo.join(name)).unwrap();
    }
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("worktree"));
}

/// 刚从旧热基线新建的工作区，目录都是刚刚建立的，但它的缓存并不新。
#[test]
fn a_fresh_copy_of_old_caches_is_still_old() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    cache(&repo, DEPS, "old");
    aged(&repo.join(DEPS), 600);
    sb.baseline(&repo, &["refresh"]);
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    let copy = sb.add(&repo, "copy");
    assert_eq!(from(&copy, DEPS).as_deref(), Some("old"));
    cache(&repo, DEPS, "main");
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("main"));
}

/// 合成时才知道来源的缓存在目标提交里不再被忽略：换用带着放得进的缓存的热基线。
#[test]
fn caches_that_do_not_fit_make_way_for_others() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    cache(&repo, DEPS, "baseline");
    sb.baseline(&repo, &["refresh"]);
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    let wt = sb.add(&repo, "wt");
    std::fs::remove_dir_all(wt.join(DEPS)).unwrap();
    for name in ["target", ".venv"] {
        cache(&wt, name, "worktree");
    }
    write(&repo.join(".gitignore"), "node_modules/\n");
    sb.commit(&repo, "ignore less");
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("baseline"));
    assert!(!new.join("target").exists() && !new.join(".venv").exists());
    assert_eq!(sb.status(&new), "");
}

#[test]
fn caches_far_below_the_root() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join("a/b/c/d/x.txt"), "x");
    sb.commit(&repo, "deep");
    let deep = "a/b/c/d/node_modules";
    let wt = sb.add(&repo, "wt");
    cache(&repo, deep, "main");
    let direct = sb.add(&repo, "direct");
    assert_eq!(from(&direct, deep).as_deref(), Some("main"));
    std::fs::remove_dir_all(repo.join(deep)).unwrap();
    std::fs::remove_dir_all(direct.join(deep)).unwrap();
    install(&wt, deep, "worktree");
    assert!(switches(&sb, &repo, &wt));
    assert_eq!(sb.kept(&repo), [deep]);
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, deep).as_deref(), Some("worktree"));
}

/// 热基线建得晚，不代表它的依赖新。
#[test]
fn newer_dependencies_replace_a_younger_baseline() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    cache(&repo, DEPS, "old");
    let wt = sb.add(&repo, "wt");
    install(&wt, DEPS, "new");
    settle();
    sb.baseline(&repo, &["refresh", "--from", "."]);
    assert!(switches(&sb, &repo, &wt));
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    assert_eq!(deps(&sb, &repo), both("new"));
}

/// 一个工作区升级依赖，合并并移除；另一个更早新建的随后也合并并移除，做过的事各不相同。
/// 热基线里已经升级的依赖不会退回去。
#[test]
fn upgraded_dependencies_are_never_downgraded() {
    type Work = fn(&Path);
    let works: [(&str, Work); 5] = [
        ("rebuilt .next", |wt| write(&wt.join(".next/app"), "built")),
        (".vite", |wt| {
            write(&wt.join("node_modules/.vite/deps/x.js"), "x")
        }),
        (".cache", |wt| {
            write(&wt.join("node_modules/.cache/x.json"), "x")
        }),
        ("npm ci on the old commit", npm_ci),
        ("nothing", |_| ()),
    ];
    std::thread::scope(|scope| {
        for (what, work) in works {
            scope.spawn(move || {
                let Some(sb) = sandbox() else { return };
                let repo = node_repo(&sb);
                let (first, second) = (sb.add(&repo, "first"), sb.add(&repo, "second"));
                upgrade(&first, "2");
                merge(&sb, &repo, &first);
                assert!(switches(&sb, &repo, &first), "{what}");
                // 主工作区还是旧依赖，不让它参与。
                std::fs::remove_dir_all(repo.join(DEPS)).unwrap();

                settle();
                work(&second);
                write(&second.join("own.txt"), what);
                merge(&sb, &repo, &second);
                if what == "nothing" {
                    let out = sb.cowwt(&repo, &["remove", "--warm", "../second"]);
                    assert_eq!(out.status.code(), Some(1));
                    let said = text(&out.stderr);
                    for part in [DEPS, "不如现有的热基线", "--from"] {
                        assert!(said.contains(part), "{said}");
                    }
                    assert!(second.exists());
                }
                assert!(!switches(&sb, &repo, &second), "{what}");
                assert_eq!(deps(&sb, &repo), both("2"), "{what}");
            });
        }
    });
}

/// 从较旧的提交新建：依赖与那个提交的锁文件一致的优先，即使源码差异更多。
#[test]
fn matching_dependencies_win_over_similar_sources() {
    let Some(sb) = sandbox() else { return };
    let repo = node_repo(&sb);
    ok(&sb.native(&repo, &["branch", "old"]));
    let wt = sb.add(&repo, "wt");
    for i in 0..10 {
        write(&wt.join(format!("own/{i}.txt")), "own");
    }
    sb.commit(&wt, "many changes");
    upgrade(&repo, "2");
    sb.commit(&repo, "deps 2");
    sb.baseline(&repo, &["refresh"]);
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    let args = ["worktree", "add", "--detach", "../new", "old"];
    ok(&sb.git(&repo, &args));
    let new = sb.root.join("new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("1"));
    assert_eq!(sb.status(&new), "");
}

/// 刚装完新依赖，或者开发服务器正在写 `.next`：主工作区的依赖与锁文件一致，不会因为还没有
/// 安静下来就换成热基线里的旧依赖。
#[test]
fn just_upgraded_dependencies_win_over_a_quiet_baseline() {
    let Some(sb) = sandbox() else { return };
    let repo = node_repo(&sb);
    cache(&repo, ".next", "old");
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), [".next", DEPS]);
    upgrade(&repo, "2");
    sb.commit(&repo, "deps 2");
    let new = sb.add(&repo, "installed");
    assert_eq!(from(&new, DEPS).as_deref(), Some("2"));

    aged(&repo.join(LOCK), 60);
    aged(&repo.join(DEPS), 60);
    install(&repo, ".next", "building");
    let new = sb.add(&repo, "building");
    assert_eq!(from(&new, DEPS).as_deref(), Some("2"));

    // 克隆期间 `.next` 又变了：少带它一项，也不换成旧依赖。
    for name in ["../installed", "../building"] {
        ok(&sb.native(&repo, &["worktree", "remove", "--force", name]));
    }
    install(&repo, ".next", "building");
    let args = ["worktree", "add", "../torn"];
    let run = sb.pause_at(&repo, "git", &args, "capture.cloned");
    write(&repo.join(".next/more"), "more");
    ok(&run.resume());
    let new = sb.root.join("torn");
    assert_eq!(from(&new, DEPS).as_deref(), Some("2"));
    assert!(!new.join(".next").exists());
    assert_eq!(sb.status(&new), "");
}

/// 第一份副本丢了一项，换来源时又发现更深处的缓存：当时的清单里没有它。
#[cfg(unix)]
#[test]
fn caches_discovered_after_the_first_copy() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join("a/b/c/x.txt"), "x");
    sb.commit(&repo, "deep");
    let wt = sb.add(&repo, "wt");
    let deep = "a/b/c/node_modules";
    for name in [DEPS, "target", deep] {
        cache(&wt, name, "worktree");
    }
    cache(&repo, DEPS, "main");
    cache(&repo, "target", "main");
    // 主工作区更新，先选它；其中一个目录读不了，只有采集时才知道。
    let locked = repo.join("node_modules/dep/a/b/c");
    std::fs::create_dir_all(&locked).unwrap();
    aged(&repo.join(DEPS), 30);
    aged(&repo.join("target"), 30);
    let allow = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&locked, mode).unwrap();
    };
    allow(0o000);
    let is_unreadable = std::fs::read_dir(&locked).is_err();
    let out = sb.git(&repo, &["worktree", "add", "../new"]);
    allow(0o755);
    ok(&out);
    if !is_unreadable {
        return;
    }
    let new = sb.root.join("new");
    for name in [DEPS, "target", deep] {
        assert_eq!(from(&new, name).as_deref(), Some("worktree"), "{name}");
    }
    assert_eq!(sb.status(&new), "");
}

/// 一个工作区的提交缺少对象：只有它排到最后，别的来源照常可用。
#[test]
fn a_commit_with_missing_objects_only_affects_itself() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    write(&wt.join("own/deep/x.txt"), "only here");
    sb.commit(&wt, "own");
    let args = ["rev-parse", "wt:own"];
    let id = text(&ok(&sb.native(&repo, &args)).stdout);
    let id = id.trim();
    let object = repo.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let _ = std::fs::remove_file(&object);
    assert!(!object.exists());
    cache(&repo, DEPS, "main");
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("main"));
    assert!(sb.cloned(&repo.join("a.txt"), &new.join("a.txt")));
    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("缓存取自"), "{said}");
    assert_eq!(sb.kept(&repo), [DEPS]);
}

/// 两个目录的名字只差大小写，各有一份规则文件：不区分大小写的卷上照样能更新热基线。
#[test]
fn rule_files_that_differ_only_in_case() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let blob = sb.root.join("rules");
    write(&blob, "out/\n");
    let args = ["hash-object", "-w", "../rules"];
    let id = text(&ok(&sb.native(&repo, &args)).stdout);
    for dir in ["Docs", "docs"] {
        let item = format!("100644,{},{dir}/.gitignore", id.trim());
        let args = ["update-index", "--add", "--cacheinfo", &item];
        ok(&sb.native(&repo, &args));
    }
    ok(&sb.native(&repo, &["commit", "-qm", "rules"]));
    ok(&sb.native(&repo, &["checkout", "-qf", "HEAD"]));
    cache(&repo, DEPS, "main");
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), [DEPS]);
    let wt = sb.add(&repo, "wt");
    install(&wt, DEPS, "worktree");
    let args = ["remove", "--warm", "--force", "../wt"];
    ok(&sb.cowwt(&repo, &args));
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, DEPS).as_deref(), Some("worktree"));
}

/// 拉取了新的锁文件却没有重新安装：装着的依赖不算与锁文件一致。
#[test]
fn a_new_lock_file_says_nothing_about_old_dependencies() {
    let Some(sb) = sandbox() else { return };
    let repo = node_repo(&sb);
    let wt = sb.add(&repo, "wt");
    upgrade(&wt, "2");
    merge(&sb, &repo, &wt);
    assert!(switches(&sb, &repo, &wt));
    assert_eq!(from(&repo, DEPS).as_deref(), Some("1"));
    assert_eq!(read(&repo.join(LOCK)), "2\n");
    assert_eq!(deps(&sb, &repo), both("2"));
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(deps(&sb, &repo), both("2"));
}

/// 装入或升级一个包看得出来，即使旁边有随时改写的临时目录。
#[test]
fn a_single_installed_package_is_noticed() {
    let npm = ("node_modules/.vite/x.js", "node_modules/dep/version");
    let pnpm = (
        "node_modules/.vite/x.js",
        "node_modules/.pnpm/dep@2/node_modules/dep/version",
    );
    let python = (
        ".venv/pyvenv.cfg",
        ".venv/lib/python3.12/site-packages/dep/version",
    );
    for (beside, package) in [npm, pnpm, python] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        let top = beside.split('/').next().unwrap();
        write(&repo.join(beside), "x");
        let before = package.replace("dep", "other").replace("@2", "@1");
        write(&repo.join(&before), "1");
        aged(&repo.join(top), 600);
        sb.baseline(&repo, &["refresh"]);
        std::fs::remove_dir_all(repo.join(top)).unwrap();
        let wt = sb.add(&repo, "wt");
        settle();
        write(&wt.join(package), "2");
        assert!(switches(&sb, &repo, &wt), "{package}");
        let new = sb.add(&repo, "new");
        assert_eq!(read(&new.join(package)), "2");
        assert_eq!(read(&new.join(&before)), "1");
    }
}

/// 依赖较新的优先于产物较新的。
#[test]
fn the_oldest_cache_decides() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join(".gitignore"), "node_modules/\n.next/\n");
    sb.commit(&repo, "ignore");
    for (name, built, installed) in [("built", 20, 500), ("installed", 100, 100)] {
        ok(&sb.native(&repo, &["worktree", "add", &format!("../{name}")]));
        let wt = sb.root.join(name);
        for (what, age) in [(".next", built), (DEPS, installed)] {
            install(&wt, what, name);
            aged(&wt.join(what), age);
        }
    }
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("installed"));
    assert_eq!(from(&new, ".next").as_deref(), Some("installed"));
}

/// 来源再多也不会漏掉排在后面的。
#[test]
fn the_last_of_many_worktrees_can_be_the_source() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    for i in 0..20 {
        let name = format!("../wt{i:02}");
        ok(&sb.native(&repo, &["worktree", "add", "--detach", &name]));
        let wt = sb.root.join(&name[3..]);
        cache(&wt, "target", "partial");
    }
    let list = text(
        &sb.native(&repo, &["worktree", "list", "--porcelain"])
            .stdout,
    );
    let last = list.lines().rfind(|l| l.starts_with("worktree ")).unwrap();
    cache(Path::new(&last["worktree ".len()..]), DEPS, "last");
    let new = sb.add(&repo, "new");
    assert_eq!(from(&new, DEPS).as_deref(), Some("last"));
}

/// 热基线的依赖比主工作区新：刷新只更新源码；用 `--from` 才换回去，并说明。
#[test]
fn refreshing_never_goes_back_unless_told_to() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    cache(&repo, DEPS, "old");
    cache(&repo, "target", "old");
    aged(&repo.join(DEPS), 600);
    let wt = sb.add(&repo, "wt");
    install(&wt, DEPS, "new");
    write(&wt.join(".venv/x"), "x");
    assert!(switches(&sb, &repo, &wt));

    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("已是最新"), "{said}");
    write(&repo.join("a.txt"), "beta\n");
    sb.commit(&repo, "beta");
    let status = sb.baseline(&repo, &["status"]);
    for part in [
        "沿用当前的缓存",
        "缺少 .venv",
        "node_modules 较旧",
        "--from",
        "clear",
    ] {
        assert!(status.contains(part), "{part}: {status}");
    }
    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("沿用当前的缓存"), "{said}");
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(read(&tree.join("a.txt")), "beta\n");
    assert_eq!(from(&tree, DEPS).as_deref(), Some("new"));
    assert!(modified(&tree.join("a.txt")) > modified(&tree.join("node_modules/from")));
    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("已是最新"), "{said}");
    assert_eq!(sb.kept_tree(&repo).unwrap(), tree);

    let said = sb.baseline(&repo, &["refresh", "--from", "."]);
    for part in ["缓存取自", "缺少 .venv", "node_modules 较旧"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let tree = sb.kept_tree(&repo).unwrap();
    assert_eq!(from(&tree, DEPS).as_deref(), Some("old"));
}

/// 默认分支没有新提交时，工作区有改进才重建热基线。
#[test]
fn refreshing_an_up_to_date_baseline_needs_an_improvement() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    cache(&repo, DEPS, "main");
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), [DEPS]);

    let record = sb.state(&repo).join("baseline.json");
    let before = read(&record);
    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("已是最新"), "{said}");
    assert_eq!(read(&record), before);

    cache(&repo, "target", "main");
    let said = sb.baseline(&repo, &["refresh"]);
    assert!(said.contains("缓存取自"), "{said}");
    assert_ne!(read(&record), before);
    assert_eq!(sb.kept(&repo), [DEPS, "target"]);
    let tree = sb.kept_tree(&repo).unwrap();
    for name in [DEPS, "target"] {
        assert_eq!(from(&tree, name).as_deref(), Some("main"), "{name}");
    }
}

/// 采集途中，来源的登记被删除又在原处重建：身份已经变了。
#[test]
fn a_source_replaced_in_place_is_noticed() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    cache(&wt, DEPS, "first");
    let args = ["worktree", "add", "../new"];
    let run = sb.pause_at(&repo, "git", &args, "capture.confirming");
    let args = ["worktree", "remove", "--force", "../wt"];
    ok(&sb.native(&repo, &args));
    ok(&sb.native(&repo, &["worktree", "add", "-f", "../wt", "wt"]));
    cache(&wt, DEPS, "second");
    ok(&run.resume());
    let new = sb.root.join("new");
    assert!(!new.join(DEPS).exists());
    assert_eq!(sb.status(&new), "");
}

/// 打不开重建锁时不移交，但移除照常；明确要求移交的报错并保留工作区。
#[test]
fn a_rebuild_lock_that_cannot_be_opened() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    for name in ["asked", "auto"] {
        let wt = sb.add(&repo, name);
        install(&wt, DEPS, name);
    }
    // 任何用户都打不开一个目录，包括 root。
    std::fs::create_dir_all(sb.state(&repo).join("baseline.lock")).unwrap();
    let out = sb.cowwt(&repo, &["remove", "--warm", "../asked"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(sb.root.join("asked").exists());
    let out = sb.git(&repo, &["worktree", "remove", "../auto"]);
    assert!(text(&ok(&out).stderr).contains("没有移交"));
    assert!(!sb.root.join("auto").exists());
    assert!(sb.kept(&repo).is_empty());
}

/// 升级之后第一次运行：旧格式的热基线不采用，连同没有 `.pin` 的旧代与 `leaving/` 一起清理。
#[test]
fn what_0_2_0_left_behind() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    let state = sb.state(&repo);
    let head = text(&ok(&sb.native(&repo, &["rev-parse", "HEAD"])).stdout);
    let old = state.join("baseline/gen.cowwt-1-1");
    cache(&old.join("tree"), DEPS, "0.2.0");
    write(&old.join("index"), "");
    let record = serde_json::json!({
        "format": 2, "commit": head.trim(), "generation": "gen.cowwt-1-1",
        "createdAt": 1, "caches": [DEPS],
    });
    write(&state.join("baseline.json"), &record.to_string());
    write(&state.join("leaving/wt.lock"), "");

    let new = sb.add(&repo, "new");
    assert!(!new.join(DEPS).exists());
    assert!(!state.join("leaving").exists());
    let status = sb.baseline(&repo, &["status"]);
    assert!(status.contains("尚未建立"), "{status}");
    assert!(old.exists(), "新建不清理");

    // 0.2.0 还在读取或重建时不动。
    let lock = cowwt_core::lock::FileLock::wait(&state.join("baseline.lock")).unwrap();
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert!(old.exists());
    drop(lock);
    ok(&sb.git(&repo, &["worktree", "prune"]));
    assert!(!old.exists());
    assert!(!state.join("baseline.json").exists());

    // 0.2.0 留下的 `cowwt-filled` 是空文件：没有变化过的缓存视为最早。
    cache(&new, DEPS, "brought");
    write(&repo.join(".git/worktrees/new/cowwt-filled"), "");
    cache(&repo, DEPS, "main");
    aged(&repo.join(DEPS), 600);
    let next = sb.add(&repo, "next");
    assert_eq!(from(&next, DEPS).as_deref(), Some("main"));
}
