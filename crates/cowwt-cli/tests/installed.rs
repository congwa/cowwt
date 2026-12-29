//! 说不准装没装完、照着哪份锁文件装的依赖，既不会带进新工作区，也不会换掉热基线；远端不响应
//! 或者锁一直被占着时，命令不会跟着卡住。

mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEPS: &str = "node_modules";
const NESTED: &str = "packages/a/node_modules";

fn sandbox() -> Option<Sandbox> {
    let sb = Sandbox::new();
    sb.supports_cow().then_some(sb)
}

/// 锁文件与依赖都是 `1`，装好已有一段时间；热基线里也是。
fn repo_with_baseline(sb: &Sandbox) -> PathBuf {
    let repo = sb.repo("repo");
    write(&repo.join(LOCK), "1\n");
    sb.commit(&repo, "deps 1");
    install(&repo, DEPS, "1");
    write(&repo.join("node_modules/other/i.js"), "1");
    aged(&repo.join(DEPS), 600);
    sb.baseline(&repo, &["refresh"]);
    assert_eq!(sb.kept(&repo), [DEPS]);
    repo
}

/// 两个包都在，并且是锁文件要求的版本。
#[track_caller]
fn assert_whole(dir: &Path, version: &str, what: &str) {
    assert_eq!(from(dir, DEPS).as_deref(), Some(version), "{what}");
    assert_eq!(read(&dir.join("node_modules/dep/i.js")), version, "{what}");
    assert!(dir.join("node_modules/other/i.js").exists(), "{what}");
}

fn remove(sb: &Sandbox, repo: &Path, name: &str) {
    let out = sb.git(repo, &["worktree", "remove", "--force", name]);
    assert_eq!(log(ok(&out)), "");
}

type Damage = fn(&Path);

/// 依赖被弄坏的几种方式，标记与锁文件都看不出来。
const DAMAGES: [(&str, Damage); 5] = [
    ("安装到一半", |dir| {
        std::fs::remove_dir_all(dir.join(DEPS)).unwrap();
        touch(&dir.join("node_modules/from"), "half");
        touch(&dir.join("node_modules/dep/i.js"), "1");
    }),
    ("升级到一半", |dir| {
        std::fs::remove_dir_all(dir.join("node_modules/dep")).unwrap();
        touch(&dir.join("node_modules/dep/i.js"), "2");
    }),
    ("删掉了一个包", |dir| {
        std::fs::remove_dir_all(dir.join("node_modules/other")).unwrap();
    }),
    ("开着开发服务器时删掉了一个包", |dir| {
        touch(&dir.join("node_modules/.vite/deps/x.js"), "x");
        std::thread::sleep(Duration::from_millis(50));
        std::fs::remove_dir_all(dir.join("node_modules/other")).unwrap();
    }),
    ("删掉了标记", |dir| {
        std::fs::remove_file(dir.join("node_modules").join(MARKER)).unwrap();
    }),
];

/// 主工作区的依赖不完整：新建与刷新都改用热基线里完整的那份。
#[test]
fn damaged_dependencies_are_never_brought() {
    std::thread::scope(|scope| {
        for (what, damage) in DAMAGES {
            scope.spawn(move || {
                let Some(sb) = sandbox() else { return };
                let repo = repo_with_baseline(&sb);
                settle();
                damage(&repo);
                assert_whole(&sb.add(&repo, "new"), "1", what);
                write(&repo.join("a.txt"), "changed\n");
                sb.commit(&repo, "work");
                sb.baseline(&repo, &["refresh"]);
                assert_whole(&sb.kept_tree(&repo).unwrap(), "1", what);
                // 没有别的来源时，宁可不带。
                sb.baseline(&repo, &["clear"]);
                remove(&sb, &repo, "../new");
                let alone = sb.add(&repo, "alone");
                assert!(!alone.join(DEPS).exists(), "{what}");
                assert_eq!(sb.status(&alone), "", "{what}");
            });
        }
    });
}

/// 移除一个依赖不完整的工作区：热基线照旧，即使它的依赖是带入之后才弄坏的。
#[test]
fn damaged_dependencies_never_replace_the_baseline() {
    std::thread::scope(|scope| {
        for (what, damage) in DAMAGES {
            for is_reinstalled in [false, true] {
                scope.spawn(move || {
                    let Some(sb) = sandbox() else { return };
                    let repo = repo_with_baseline(&sb);
                    let before = sb.kept_tree(&repo);
                    let wt = sb.add(&repo, "wt");
                    assert_whole(&wt, "1", what);
                    settle();
                    if is_reinstalled {
                        write(&wt.join("node_modules/dep/i.js"), "1");
                        settle();
                    }
                    // 只有产物是新的，也不能让残缺的依赖搭着进去。
                    write(&wt.join("target/debug/app"), "built");
                    damage(&wt);
                    let status = sb.baseline(&repo, &["status"]);
                    assert!(status.contains("node_modules 不完整"), "{what}: {status}");
                    remove(&sb, &repo, "../wt");
                    assert_eq!(sb.kept_tree(&repo), before, "{what}");
                });
            }
        }
    });
}

/// 装完之后，prisma、electron 会把下载的程序写进自己的包，开发服务器会建立自己的目录：依赖
/// 照常带入。但在那之前删掉的包，仍然看得出来。
#[test]
fn what_tools_write_afterwards_does_not_matter() {
    let lock = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      dep:\n        version: 1\n      other:\n        version: 1\n";
    for is_damaged in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(LOCK), lock);
        sb.commit(&repo, "deps");
        install(&repo, DEPS, "1");
        write(&repo.join("node_modules/other/i.js"), "1");
        settle();
        if is_damaged {
            std::fs::remove_dir_all(repo.join("node_modules/other")).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        touch(&repo.join("node_modules/dep/engine.node"), "x");
        touch(&repo.join("node_modules/.vite/deps/x.js"), "x");
        settle();
        // 从原处带入，再从副本带入。
        for name in ["first", "second"] {
            let wt = sb.add(&repo, name);
            if is_damaged {
                assert!(!wt.join(DEPS).exists(), "{name}");
            } else {
                assert_whole(&wt, "1", name);
                assert!(wt.join("node_modules/dep/engine.node").exists(), "{name}");
            }
            sb.baseline(&repo, &["refresh"]);
            assert_eq!(sb.kept(&repo).is_empty(), is_damaged, "{name}");
        }
    }
}

/// 装完之后立刻切换到锁文件不同的分支：装着的仍是原来那一份。
#[test]
fn switching_branches_right_after_installing() {
    for has_baseline in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        if !has_baseline {
            sb.baseline(&repo, &["clear"]);
        }
        ok(&sb.native(&repo, &["checkout", "-qb", "next"]));
        write(&repo.join(LOCK), "2\n");
        sb.commit(&repo, "deps 2");
        install(&repo, DEPS, "2");
        write(&repo.join("node_modules/other/i.js"), "2");
        ok(&sb.native(&repo, &["checkout", "-q", "main"]));
        let old = sb.add(&repo, "old");
        if has_baseline {
            assert_whole(&old, "1", "main");
        } else {
            assert!(!old.join(DEPS).exists());
        }
        let args = ["worktree", "add", "--detach", "../new", "next"];
        ok(&sb.git(&repo, &args));
        // 主工作区的锁文件已经换回去，无从知道装的就是 `next` 的那一份。
        assert!(!sb.root.join("new").join(DEPS).exists());
    }
}

/// 采集途中换了锁文件，或者又装了别的版本：不会带来对不上的。
#[test]
fn a_lock_file_that_changes_during_the_capture() {
    for point in ["observed", "capture.listed", "capture.cloned"] {
        let Some(sb) = sandbox() else { return };
        let repo = repo_with_baseline(&sb);
        let args = ["worktree", "add", "../new"];
        let run = sb.pause_at(&repo, "git", &args, point);
        write(&repo.join(LOCK), "2\n");
        install(&repo, DEPS, "2");
        write(&repo.join("node_modules/other/i.js"), "2");
        ok(&run.resume());
        let new = sb.root.join("new");
        if new.join(DEPS).exists() {
            assert_whole(&new, "1", point);
        }
        assert_eq!(sb.status(&new), "");
    }
}

/// bun 不写标记，yarn 2 以上在执行安装脚本之前就写好标记，都无从知道装完没有。
#[test]
fn package_managers_that_leave_no_proof() {
    for (lock, marker) in [("bun.lock", None), ("yarn.lock", Some(".yarn-state.yml"))] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(lock), "1\n");
        sb.commit(&repo, "deps");
        touch(&repo.join("node_modules/dep/i.js"), "1");
        if let Some(name) = marker {
            touch(&repo.join(DEPS).join(name), "x");
        }
        write(&repo.join("target/debug/app"), "built");
        aged(&repo.join(DEPS), 600);
        let new = sb.add(&repo, "new");
        assert!(!new.join(DEPS).exists(), "{lock}");
        // 别的缓存不受影响。
        assert!(new.join("target/debug/app").exists(), "{lock}");
        assert_eq!(sb.status(&new), "");
    }
}

/// 真正的 npm 标记：锁文件要求的每个包都装好了才带。
#[test]
fn what_npm_writes_down() {
    let package = |version: &str| format!(r#""node_modules/dep": {{"version": "{version}"}}"#);
    let lock = |own: &str, version: &str| {
        format!(
            r#"{{"lockfileVersion": 3, "packages": {{{own}{}}}}}"#,
            package(version)
        )
    };
    for (installed, wanted) in [("1.0.0", "1.0.0"), ("1.0.0", "2.0.0")] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        let own = r#""": {"name": "x"}, "#;
        write(&repo.join("package-lock.json"), &lock(own, wanted));
        sb.commit(&repo, "deps");
        touch(&repo.join("node_modules/dep/i.js"), installed);
        touch(
            &repo.join("node_modules/.package-lock.json"),
            &lock("", installed),
        );
        // 项目自己的 postinstall 在这之后才执行。
        std::thread::sleep(Duration::from_millis(50));
        touch(&repo.join("node_modules/.prisma/client.js"), "x");
        let new = sb.add(&repo, "new");
        let is_brought = new.join("node_modules/dep/i.js").exists();
        assert_eq!(is_brought, installed == wanted, "{installed} {wanted}");
    }
}

/// 一次安装建立的几个 `node_modules` 同进同出：少了其中一个，里面的包会静默地换成上级目录
/// 里的另一个版本。
#[test]
fn workspaces_are_brought_together() {
    for is_damaged in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join("packages/a/a.txt"), "a");
        write(&repo.join(LOCK), "1\n");
        sb.commit(&repo, "workspace");
        write(&repo.join("node_modules/dep/i.js"), "1");
        write(&repo.join(NESTED).join("dep/i.js"), "2");
        // 标记最后才写。
        aged(&repo.join(NESTED), 600);
        aged(&repo.join(DEPS), 600);
        if is_damaged {
            std::fs::remove_dir_all(repo.join(NESTED).join("dep")).unwrap();
            touch(&repo.join(NESTED).join("dep/i.js"), "3");
        }
        let new = sb.add(&repo, "new");
        for name in [DEPS, NESTED] {
            assert_eq!(new.join(name).exists(), !is_damaged, "{name}");
        }
        assert_eq!(sb.status(&new), "");
    }
}

/// 其他按锁文件安装的缓存同样如此；没有锁文件可比的照常带入。
#[test]
fn other_caches_follow_their_lock_files() {
    for (name, lock) in [("target", "Cargo.lock"), (".venv", "uv.lock")] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(lock), "1\n");
        sb.commit(&repo, "deps 1");
        aged(&repo.join(lock), 600);
        cache(&repo, name, "1");
        let same = sb.add(&repo, "same");
        assert_eq!(from(&same, name).as_deref(), Some("1"), "{name}");
        // 只换了锁文件。
        write(&repo.join(lock), "2\n");
        sb.commit(&repo, "deps 2");
        remove(&sb, &repo, "../same");
        sb.baseline(&repo, &["clear"]);
        let other = sb.add(&repo, "other");
        assert!(!other.join(name).exists(), "{name}");
        // 目标里没有锁文件，无从比较。
        ok(&sb.native(&repo, &["rm", "-q", lock]));
        sb.commit(&repo, "no lock");
        let free = sb.add(&repo, "free");
        assert_eq!(from(&free, name).as_deref(), Some("1"), "{name}");
    }
}

/// 部分克隆的仓库，远端不再响应：移除工作区不联网也不等待，热基线照旧；内容没有下载过的锁
/// 文件也认得出来。
#[cfg(unix)]
#[test]
fn a_remote_that_never_answers() {
    // 锁文件换了，移交前就知道不行；没换的要到写出源码时才发现缺少内容。
    for has_new_lock in [false, true] {
        never_answers(has_new_lock);
    }
}

#[cfg(unix)]
fn never_answers(has_new_lock: bool) {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = sandbox() else { return };
    let origin = repo_with_baseline(&sb);
    for key in ["allowFilter", "allowAnySHA1InWant"] {
        let key = format!("uploadpack.{key}");
        ok(&sb.native(&origin, &["config", &key, "true"]));
    }
    let url = format!("file://{}", origin.display());
    let args = ["clone", "-q", "--filter=blob:none", &url, "partial"];
    ok(&sb.native(&sb.root, &args));
    let repo = sb.root.join("partial");
    cache(&repo, DEPS, "1");
    let wt = sb.add(&repo, "wt");
    install(&wt, DEPS, "again");

    // 新的提交已经取回，其中的内容还没有。
    if has_new_lock {
        write(&origin.join(LOCK), "2\n");
    }
    write(&origin.join("a.txt"), "beta\n");
    sb.commit(&origin, "deps 2");
    ok(&sb.native(&repo, &["fetch", "-q"]));
    let (asked, hang) = (sb.root.join("asked"), sb.root.join("hang"));
    let script = format!(
        "#!/bin/sh\necho x >> '{}'\nexec sleep 60\n",
        asked.display()
    );
    write(&hang, &script);
    std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
    let set = |key: &str, value: &str| ok(&sb.native(&repo, &["config", key, value])).status;
    set("remote.origin.url", "ssh://nowhere/x");
    set("core.sshCommand", hang.to_str().unwrap());

    let before = sb.kept_tree(&repo);
    let run = sb.start(&repo, "git", &["worktree", "remove", "--force", "../wt"]);
    let out = finish_within(run, Duration::from_secs(20));
    assert_eq!(log(ok(&out)), "");
    assert!(!wt.exists());
    assert_eq!(sb.kept_tree(&repo), before);
    let run = sb.start(&repo, "cowwt", &["baseline", "status"]);
    ok(&finish_within(run, Duration::from_secs(20)));
    assert!(!asked.exists(), "联网了");
}

/// 锁一直被别的进程占着：每条命令最多等一次，之后照常完成。
#[test]
fn locks_that_are_never_released() {
    use cowwt_core::lock::FileLock;
    std::thread::scope(|scope| {
        for (which, limit) in [("repos", 8), ("worktrees", 18)] {
            scope.spawn(move || {
                let sb = Sandbox::new();
                let repo = sb.repo("repo");
                cache(&repo, "target", "main");
                let path = match which {
                    "repos" => sb.home.join(".cowwt/repos.lock"),
                    _ => sb.state(&repo).join("worktrees.lock"),
                };
                let _held = FileLock::wait(&path).unwrap();
                for args in [
                    ["worktree", "add", "../wt"],
                    ["worktree", "remove", "../wt"],
                ] {
                    let run = sb.start(&repo, "git", &args);
                    ok(&finish_within(run, Duration::from_secs(limit)));
                }
            });
        }
    });
}

/// 装入途中位置被占用：还没有装入的不再装入，不会只剩外层的那一个。
#[test]
fn an_install_interrupted_by_someone_else() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join(LOCK), "1\n");
    touch(&repo.join("packages/a/a.txt"), "a");
    sb.commit(&repo, "workspace");
    write(&repo.join("node_modules/dep/i.js"), "1");
    write(&repo.join(NESTED).join("dep/i.js"), "2");
    for dir in [NESTED, DEPS] {
        aged(&repo.join(dir), 60);
    }
    let args = ["worktree", "add", "../new"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-installing");
    let new = sb.root.join("new");
    touch(&new.join(NESTED).join("mine"), "x");
    ok(&run.resume());
    assert!(!new.join(DEPS).exists());
    assert_eq!(read(&new.join(NESTED).join("mine")), "x");
}
