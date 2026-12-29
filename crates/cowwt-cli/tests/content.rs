//! 锁文件相同，缓存里的内容却可能属于另一个分支，或者换了位置就用不了：这些一律不照搬。

mod common;
use common::*;
use std::path::{Path, PathBuf};

const DEPS: &str = "node_modules";
const NESTED: &str = "packages/a/node_modules";

fn sandbox() -> Option<Sandbox> {
    let sb = Sandbox::new();
    sb.supports_cow().then_some(sb)
}

/// `main` 与 `feat` 的锁文件相同，`path` 的内容不同；停在 `feat` 上。
fn two_branches(sb: &Sandbox, path: &str) -> PathBuf {
    let repo = sb.repo("repo");
    write(&repo.join(LOCK), "1\n");
    touch(&repo.join(path), "main");
    sb.commit(&repo, "main");
    ok(&sb.native(&repo, &["checkout", "-qb", "feat"]));
    touch(&repo.join(path), "feat");
    sb.commit(&repo, "feat");
    repo
}

fn add_from(sb: &Sandbox, repo: &Path, name: &str, commit: &str) -> PathBuf {
    let at = format!("../{name}");
    let out = sb.git(repo, &["worktree", "add", "-q", "-b", name, &at, commit]);
    assert_eq!(log(ok(&out)), "", "{name}");
    let at = cowwt_core::fs::canonical(&repo.join(at));
    assert_eq!(sb.status(&at), "", "{name}");
    at
}

/// 补丁相同的提交照常带入，不同的不带；带入之后再作为来源也一样。
#[test]
fn dependencies_patched_by_the_project() {
    let Some(sb) = sandbox() else { return };
    let repo = two_branches(&sb, "patches/dep.patch");
    install(&repo, DEPS, "feat");
    settle();
    let same = add_from(&sb, &repo, "same", "feat");
    assert_eq!(from(&same, DEPS).as_deref(), Some("feat"));
    assert!(!add_from(&sb, &repo, "other", "main").join(DEPS).exists());
    // 热基线固定在 main。
    sb.cowwt(&repo, &["baseline", "refresh"]);
    assert!(!sb.kept(&repo).contains(&DEPS.to_owned()));
    // 主工作区不再带着，只剩新建时带入的那一份。
    std::fs::remove_dir_all(repo.join(DEPS)).unwrap();
    let again = add_from(&sb, &repo, "again", "feat");
    assert_eq!(from(&again, DEPS).as_deref(), Some("feat"));
    assert!(!add_from(&sb, &repo, "main2", "main").join(DEPS).exists());
}

/// 装完之后补丁又变了：磁盘上的补丁与目标相同，也不说明装的时候就是它。
#[test]
fn patches_that_changed_after_the_install() {
    type Change = fn(&Sandbox, &Path);
    let changes: [(&str, Change); 4] = [
        ("换到补丁不同的分支", |sb, repo| {
            ok(&sb.native(repo, &["checkout", "-q", "main"]));
        }),
        ("换到没有补丁的提交", |sb, repo| {
            ok(&sb.native(repo, &["checkout", "-q", "--detach", "main~1"]));
        }),
        ("改了还没有提交", |_, repo| {
            touch(&repo.join("patches/dep.patch"), "edited");
        }),
        ("多出没有跟踪的补丁", |_, repo| {
            touch(&repo.join("patches/new.patch"), "new");
        }),
    ];
    for (what, change) in changes {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(LOCK), "1\n");
        sb.commit(&repo, "no patches");
        touch(&repo.join("patches/dep.patch"), "main");
        sb.commit(&repo, "main");
        ok(&sb.native(&repo, &["checkout", "-qb", "feat"]));
        touch(&repo.join("patches/dep.patch"), "feat");
        sb.commit(&repo, "feat");
        install(&repo, DEPS, "feat");
        settle();
        change(&sb, &repo);
        let new = add_from(&sb, &repo, "new", "HEAD");
        assert!(!new.join(DEPS).exists(), "{what}");
    }
}

/// 与补丁无关的提交不影响带入。
#[test]
fn commits_after_the_install_that_leave_patches_alone() {
    let Some(sb) = sandbox() else { return };
    let repo = two_branches(&sb, "patches/dep.patch");
    install(&repo, DEPS, "feat");
    settle();
    write(&repo.join("a.txt"), "changed\n");
    sb.commit(&repo, "work");
    let new = add_from(&sb, &repo, "new", "HEAD");
    assert_eq!(from(&new, DEPS).as_deref(), Some("feat"));
}

/// 稀疏检出里没有写出的补丁，装依赖时也没有用上。
#[test]
fn patches_outside_a_sparse_checkout() {
    let Some(sb) = sandbox() else { return };
    let repo = two_branches(&sb, "outside/x.patch");
    ok(&sb.native(&repo, &["sparse-checkout", "set", "src"]));
    assert!(!repo.join("outside").exists());
    install(&repo, DEPS, "feat");
    settle();
    let new = add_from(&sb, &repo, "new", "feat");
    assert_eq!(from(&new, DEPS).as_deref(), Some("feat"));
}

/// 生成的客户端旁边有它所依据的 schema，与目标的相同才带入，不看时间。
#[test]
fn clients_generated_from_a_schema() {
    let Some(sb) = sandbox() else { return };
    let repo = two_branches(&sb, "prisma/schema.prisma");
    install(&repo, DEPS, "1");
    let copy = repo.join("node_modules/.prisma/client/schema.prisma");
    // 只装了包，还没有生成。
    settle();
    assert!(add_from(&sb, &repo, "plain", "main").join(DEPS).exists());
    ok(&sb.git(&repo, &["worktree", "remove", "--force", "../plain"]));
    sb.cowwt(&repo, &["baseline", "clear"]);
    touch(&copy, "feat");
    settle();
    assert!(add_from(&sb, &repo, "same", "feat").join(DEPS).exists());
    ok(&sb.git(&repo, &["worktree", "remove", "--force", "../same"]));
    sb.cowwt(&repo, &["baseline", "clear"]);
    assert!(!add_from(&sb, &repo, "other", "main").join(DEPS).exists());
    // 源码换了分支，客户端没有重新生成。
    ok(&sb.native(&repo, &["checkout", "-q", "main"]));
    assert!(!add_from(&sb, &repo, "stale", "main").join(DEPS).exists());
    touch(&copy, "main");
    settle();
    assert!(add_from(&sb, &repo, "fresh", "main").join(DEPS).exists());
}

/// 从本地目录复制安装的 Python 包不带；可编辑安装只指向那个目录，照常带入。
#[test]
fn python_packages_copied_from_the_repository() {
    for is_editable in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = two_branches(&sb, "local/x.py");
        cache(&repo, ".venv", "feat");
        let about = repo.join(".venv/lib/python3/site-packages/x-1.dist-info/direct_url.json");
        let info = if is_editable {
            r#""editable": true"#
        } else {
            ""
        };
        touch(
            &about,
            &format!(r#"{{"url": "file:///x/local", "dir_info": {{{info}}}}}"#),
        );
        aged(&repo.join(".venv"), 60);
        let new = add_from(&sb, &repo, "new", "main");
        assert_eq!(new.join(".venv").exists(), is_editable);
    }
}

/// 目标里没有那个包：它的 `node_modules` 不带，其余的照常带入。
#[test]
fn a_package_that_the_target_does_not_have() {
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join(LOCK), "1\n");
    sb.commit(&repo, "one");
    ok(&sb.native(&repo, &["checkout", "-qb", "feat"]));
    touch(&repo.join("packages/a/a.txt"), "a");
    sb.commit(&repo, "two");
    write(&repo.join("node_modules/dep/i.js"), "1");
    write(&repo.join(NESTED).join("dep/i.js"), "2");
    for dir in [NESTED, DEPS] {
        aged(&repo.join(dir), 60);
    }
    let new = add_from(&sb, &repo, "new", "main");
    assert!(new.join(DEPS).exists() && !new.join("packages").exists());
}

/// 正式构建的结果不带，`next start` 才会提示先构建；其余的缓存照常带入，来源不受影响。
#[test]
fn production_builds_are_left_out() {
    let Some(sb) = sandbox() else { return };
    let repo = two_branches(&sb, "app/page.js");
    touch(&repo.join(".git/info/exclude"), ".next/\n");
    for name in ["BUILD_ID", "standalone/.next/BUILD_ID", "server/BUILD_ID"] {
        touch(&repo.join(".next").join(name), "feat");
    }
    aged(&repo.join(".next"), 60);
    let check = |at: &Path| {
        assert!(!at.join(".next/BUILD_ID").exists());
        assert!(!at.join(".next/standalone/.next/BUILD_ID").exists());
        assert_eq!(read(&at.join(".next/server/BUILD_ID")), "feat");
    };
    check(&add_from(&sb, &repo, "new", "main"));
    sb.baseline(&repo, &["refresh"]);
    check(&sb.kept_tree(&repo).unwrap());
    assert_eq!(read(&repo.join(".next/BUILD_ID")), "feat");
}

/// 指到工作区外面的相对链接与启动脚本，在任何深度的新工作区里都指向原处，经过热基线也一样。
#[cfg(unix)]
#[test]
fn links_that_leave_the_worktree() {
    for through_baseline in [false, true] {
        let Some(sb) = sandbox() else { return };
        let repo = sb.repo("repo");
        write(&repo.join(LOCK), "1\n");
        sb.commit(&repo, "deps");
        touch(&sb.root.join("store/dep/cli.js"), "stored");
        write(&repo.join("node_modules/other/i.js"), "1");
        write(&repo.join("node_modules/.pnpm/in/i.js"), "inside");
        let links = [
            ("node_modules/dep", "../../store/dep"),
            ("node_modules/in", ".pnpm/in"),
            (".venv/lib/dep", "../../../store/dep"),
        ];
        for (at, to) in links {
            let at = repo.join(at);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, at).unwrap();
        }
        let launcher = "#!/bin/sh\nbasedir=$(cd \"$(dirname \"$0\")\" && pwd)\ncat \"$basedir/../../../store/dep/cli.js\" \"$basedir/../in/i.js\"\n";
        touch(&repo.join("node_modules/.bin/tool"), launcher);
        touch(&repo.join(".venv/pyvenv.cfg"), "x");
        finish_install(&repo.join(DEPS));
        for dir in [DEPS, ".venv"] {
            aged(&repo.join(dir), 60);
        }
        if through_baseline {
            sb.baseline(&repo, &["refresh"]);
            let kept = sb.kept_tree(&repo).unwrap();
            assert_eq!(read(&kept.join("node_modules/dep/cli.js")), "stored");
            for dir in [DEPS, ".venv"] {
                std::fs::remove_dir_all(repo.join(dir)).unwrap();
            }
        }
        for (i, at) in ["../near", "../far/a/b", ".claude/worktrees/in"]
            .iter()
            .enumerate()
        {
            let branch = format!("b{i}");
            ok(&sb.git(&repo, &["worktree", "add", "-q", "-b", &branch, at]));
            let new = cowwt_core::fs::canonical(&repo.join(at));
            for link in ["node_modules/dep/cli.js", ".venv/lib/dep/cli.js"] {
                assert_eq!(read(&new.join(link)), "stored", "{at} {link}");
                let real = new.join(link).canonicalize().unwrap();
                assert!(real.starts_with(sb.root.join("store")), "{at} {link}");
            }
            let own = std::fs::read_link(new.join("node_modules/in")).unwrap();
            assert_eq!(own, Path::new(".pnpm/in"));
            let mut run = std::process::Command::new("/bin/sh");
            let out = run.arg(new.join("node_modules/.bin/tool")).output();
            assert_eq!(text(&ok(&out.unwrap()).stdout), "storedinside", "{at}");
        }
    }
}

/// 一次安装的几个 `node_modules`，在采集之后才发现其中一个放不进去：另一个也不带。
#[test]
fn an_install_is_never_torn_apart() {
    // 只有一部分被忽略、里面又带着规则文件的，要到合成时才知道不能带。
    let Some(sb) = sandbox() else { return };
    let repo = sb.repo("repo");
    write(&repo.join(LOCK), "1\n");
    touch(&repo.join("packages/a/a.txt"), "a");
    let rules = "/node_modules/\n/packages/*/node_modules/*\n/target/\n";
    touch(&repo.join(".gitignore"), rules);
    sb.commit(&repo, "workspace");
    write(&repo.join("node_modules/dep/i.js"), "1");
    write(&repo.join(NESTED).join("dep/i.js"), "2");
    touch(&repo.join(NESTED).join("dep/.gitignore"), "x\n");
    finish_install(&repo.join(DEPS));
    write(&repo.join("target/debug/app"), "built");
    for dir in ["target", NESTED, DEPS] {
        aged(&repo.join(dir), 60);
    }
    let check = |at: &Path| {
        assert!(!at.join(DEPS).exists() && !at.join(NESTED).exists());
        assert!(at.join("target/debug/app").exists());
    };
    check(&add_from(&sb, &repo, "new", "HEAD"));
    sb.baseline(&repo, &["refresh"]);
    check(&sb.kept_tree(&repo).unwrap());
}
