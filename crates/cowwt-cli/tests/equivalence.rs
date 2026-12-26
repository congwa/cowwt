//! 与原生 `git worktree add` 的等价性：输出、退出码、内容、索引与分支。

mod common;
use common::*;
use std::path::Path;

/// 用同样的参数分别走 cowwt 与原生 git，比较一切可观察结果。
fn compare(sb: &Sandbox, repo: &Path, extra: &[&str], rev: Option<&str>) {
    let run = |fast: bool, name: &str| {
        let path = sb.root.join(name);
        let branch = format!("b-{name}");
        let mut args: Vec<&str> = vec!["worktree", "add"];
        for a in extra {
            args.push(if *a == "BRANCH" { &branch } else { a });
        }
        let p = path.to_str().unwrap();
        args.push(p);
        args.extend(rev);
        let out = if fast {
            sb.git(repo, &args)
        } else {
            sb.native(repo, &args)
        };
        (out, path)
    };
    // 名字等长，便于直接比较文本输出。
    let (fast, a) = run(true, "wt-fast");
    let (slow, b) = run(false, "wt-slow");
    let norm = |t: &[u8]| text(t).replace("wt-fast", "WT").replace("wt-slow", "WT");
    assert_eq!(fast.status.code(), slow.status.code());
    assert_eq!(norm(&fast.stdout), norm(&slow.stdout), "stdout");
    assert_eq!(norm(&fast.stderr), norm(&slow.stderr), "stderr");
    assert_eq!(a.exists(), b.exists());
    if a.exists() {
        assert_eq!(snapshot(&a), snapshot(&b), "工作区内容");
        let q = |d: &Path, args: &[&str]| norm(&sb.native(d, args).stdout);
        for args in [
            &["status", "--porcelain=v2", "--branch"][..],
            &["ls-files", "-s", "-v"],
            &["config", "--get-regexp", "^branch\\."],
            &["fsck", "--no-dangling"],
        ] {
            assert_eq!(q(&a, args), q(&b, args), "{args:?}");
        }
        for d in [&a, &b] {
            ok(&sb.native(
                repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    "--force",
                    d.to_str().unwrap(),
                ],
            ));
        }
    }
    sb.native(
        repo,
        &[
            "branch",
            "-D",
            "b-wt-fast",
            "b-wt-slow",
            "wt-fast",
            "wt-slow",
        ],
    );
}

#[test]
fn common_argument_forms() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("a.txt"), "beta\n");
    sb.commit(&repo, "second");
    for (extra, rev) in [
        (&["-b", "BRANCH"][..], None),
        (&[], None),
        (&["--detach"], None),
        (&["-d", "-q"], Some("HEAD~1")),
        (&["-B", "BRANCH", "--no-track"], Some("HEAD~1")),
        (&["--lock", "--reason", "x", "--detach"], None),
        (&["--checkout", "--detach"], None),
        (&["--no-checkout", "--detach"], None),
        (&["--orphan", "-b", "BRANCH"], None),
        (&["--detach"], Some("no-such-rev")),
        (&["--bogus"], None),
        (&[], Some("main")),
    ] {
        compare(&sb, &repo, extra, rev);
    }
}

#[test]
fn source_is_actually_cloned() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    let f = "src/m1/f1.txt";
    assert!(sb.cloned(&repo.join(f), &wt.join(f)));
    // 写入互不影响。
    write(&wt.join(f), "changed");
    assert!(read(&repo.join(f)).starts_with("file 1\n"));
    assert_eq!(sb.status(&repo), "");
    assert_eq!(sb.status(&wt), format!(" M {f}\n"));
}

#[test]
fn dirty_source_never_leaks() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("a.txt"), "dirty\n");
    write(&repo.join("src/m1/f1.txt"), "dirty\n");
    write(&repo.join("src/m1/untracked.txt"), "junk\n");
    write(&repo.join("junkdir/x"), "junk\n");
    write(&repo.join("staged.txt"), "staged\n");
    std::fs::remove_file(repo.join("src/m2/f2.txt")).unwrap();
    ok(&sb.native(&repo, &["add", "staged.txt"]));
    write(&repo.join("src/m3/f3.txt"), "assumed\n");
    ok(&sb.native(
        &repo,
        &["update-index", "--assume-unchanged", "src/m3/f3.txt"],
    ));
    write(&repo.join("src/m4/f4.txt"), "skipped\n");
    ok(&sb.native(&repo, &["update-index", "--skip-worktree", "src/m4/f4.txt"]));
    let before = sb.status(&repo);
    compare(&sb, &repo, &["--detach"], None);
    assert_eq!(sb.status(&repo), before);
}

#[test]
fn same_size_edit_with_restored_mtime_is_detected() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let f = repo.join("a.txt");
    let mtime = f.metadata().unwrap().modified().unwrap();
    std::fs::write(&f, "ALPHA\n").unwrap();
    let h = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
    h.set_modified(mtime).unwrap();
    drop(h);
    ok(&sb.git(&repo, &["worktree", "add", "../wt"]));
    if cfg!(unix) {
        assert_eq!(read(&sb.root.join("wt/a.txt")), "alpha\n");
    }
}

#[test]
fn different_commits_and_type_changes() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["branch", "old"]));
    std::fs::remove_dir_all(repo.join("src/m1")).unwrap();
    write(&repo.join("src/m1"), "now a file\n");
    write(&repo.join("new/deep/file"), "n\n");
    std::fs::remove_file(repo.join("a.txt")).unwrap();
    write(&repo.join("a.txt/inner"), "now a dir\n");
    sb.commit(&repo, "reshape");
    compare(&sb, &repo, &["--detach"], Some("old"));
    ok(&sb.native(&repo, &["checkout", "-q", "old"]));
    settle();
    compare(&sb, &repo, &["--detach"], Some("main"));
}

#[test]
fn gitattributes_differences_are_respected() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("sub/.gitattributes"), "*.txt text eol=crlf\n");
    write(&repo.join("sub/x.txt"), "one\ntwo\n");
    write(&repo.join("other/y.txt"), "one\n");
    sb.commit(&repo, "crlf");
    ok(&sb.native(&repo, &["checkout", "-q", "--", "."]));
    ok(&sb.native(&repo, &["branch", "crlf"]));
    write(&repo.join("sub/.gitattributes"), "*.txt text eol=lf\n");
    sb.commit(&repo, "lf");
    compare(&sb, &repo, &["--detach"], Some("crlf"));
    // 未提交、未跟踪的属性文件同样不能影响新工作区。
    write(&repo.join("sub/.gitattributes"), "*.txt text eol=crlf\n");
    write(&repo.join("other/.gitattributes"), "*.txt text eol=crlf\n");
    compare(&sb, &repo, &["--detach"], None);
}

#[test]
fn index_formats() {
    let sb = Sandbox::new();
    for (name, settings) in [
        ("v4", &[("index.version", "4")][..]),
        ("split", &[("core.splitIndex", "true")]),
        ("skiphash", &[("index.skipHash", "true")]),
        ("manyfiles", &[("feature.manyFiles", "true")]),
    ] {
        let repo = sb.repo(name);
        for (k, v) in settings {
            ok(&sb.native(&repo, &["config", k, v]));
        }
        write(&repo.join("extra.txt"), "e\n");
        sb.commit(&repo, "more");
        ok(&sb.native(&repo, &["update-index", "--force-write-index"]));
        settle();
        compare(&sb, &repo, &["--detach"], None);
        ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}-wt")]));
        let f = "src/m1/f1.txt";
        if sb.supports_cow() {
            assert!(
                sb.cloned(&repo.join(f), &sb.root.join(format!("{name}-wt")).join(f)),
                "{name} 没有走克隆"
            );
        }
    }
}

#[test]
fn sha256_repository() {
    let sb = Sandbox::new();
    let dir = sb.root.join("sha256");
    std::fs::create_dir_all(&dir).unwrap();
    ok(&sb.native(&dir, &["init", "-q", "--object-format=sha256"]));
    write(&dir.join("f"), &"data\n".repeat(5000));
    sb.commit(&dir, "init");
    compare(&sb, &dir, &["--detach"], None);
    if sb.supports_cow() {
        ok(&sb.git(&dir, &["worktree", "add", "../s-wt"]));
        assert!(sb.cloned(&dir.join("f"), &sb.root.join("s-wt/f")));
    }
}

#[test]
fn submodules_stay_unpopulated() {
    let sb = Sandbox::new();
    let lib = sb.repo("lib");
    let repo = sb.repo("repo");
    ok(&sb.native(
        &repo,
        &[
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "vendor/lib",
        ],
    ));
    sb.commit(&repo, "submodule");
    compare(&sb, &repo, &["--detach"], None);
}

#[test]
fn sparse_checkout() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["sparse-checkout", "set", "src/m1"]));
    settle();
    compare(&sb, &repo, &["--detach"], None);
    ok(&sb.native(
        &repo,
        &["sparse-checkout", "set", "--sparse-index", "src/m2"],
    ));
    settle();
    compare(&sb, &repo, &["--detach"], None);
}

#[test]
fn repositories_without_commits_or_outside_git() {
    let sb = Sandbox::new();
    let empty = sb.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    ok(&sb.native(&empty, &["init", "-q"]));
    compare(&sb, &empty, &[], None);
    let nowhere = sb.root.join("nowhere");
    std::fs::create_dir_all(&nowhere).unwrap();
    compare(&sb, &nowhere, &[], None);
}

#[test]
fn bare_repository_with_worktrees() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let bare = sb.root.join("b.git");
    ok(&sb.native(&sb.root, &["clone", "-q", "--bare", "repo", "b.git"]));
    compare(&sb, &bare, &["--detach"], None);
    ok(&sb.git(&bare, &["worktree", "add", "../one", "main"]));
    settle();
    ok(&sb.git(&bare, &["worktree", "add", "-b", "two", "../two"]));
    assert_eq!(
        snapshot(&sb.root.join("one")),
        snapshot(&sb.root.join("two"))
    );
    drop(repo);
}

#[test]
fn global_options_and_subdirectories() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.git(
        &sb.root,
        &[
            "-C", "repo", "-C", "src", "worktree", "add", "-b", "x", "../../w1",
        ],
    ));
    assert_eq!(snapshot(&sb.root.join("w1")), snapshot(&repo));
    ok(&sb.git(&sb.root, &["--git-dir=repo/.git", "worktree", "add", "w2"]));
    assert_eq!(sb.status(&sb.root.join("w2")), "");
    // 临时覆盖换行配置时必须按新配置检出。
    ok(&sb.git(
        &repo,
        &["-c", "core.autocrlf=true", "worktree", "add", "../w3"],
    ));
    assert_eq!(read(&sb.root.join("w3/a.txt")), "alpha\r\n");
}

#[test]
fn nested_inside_the_source() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/p/i.js"), "x");
    for name in ["one", "two"] {
        let path = format!(".claude/worktrees/{name}");
        ok(&sb.git(&repo, &["worktree", "add", &path]));
        let wt = repo.join(&path);
        assert_eq!(sb.status(&wt), "");
        assert_eq!(wt.join("node_modules/p/i.js").exists(), sb.supports_cow());
        assert!(!wt.join(".claude").exists(), "不应嵌套带入其他工作区");
    }
}

#[cfg(unix)]
#[test]
fn post_checkout_hook_matches_native() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let hook = repo.join(".git/hooks/post-checkout");
    write(
        &hook,
        "#!/bin/sh\necho \"args=$* pwd=$(basename \"$PWD\") dir=$GIT_DIR tree=$GIT_WORK_TREE\"\ntest -f a.txt || exit 9\nexit 3\n",
    );
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    compare(&sb, &repo, &["--detach"], None);
    ok(&sb.native(&repo, &["config", "hook.extra.event", "post-checkout"]));
    ok(&sb.native(&repo, &["config", "hook.extra.command", "echo extra"]));
    compare(&sb, &repo, &["--detach"], None);
}

#[test]
fn other_commands_pass_straight_through() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    for args in [
        &["status"][..],
        &["rev-parse", "HEAD"],
        &["worktree", "list"],
        &["worktree"],
        &["nonsense"],
        &["log", "--oneline"],
    ] {
        let (a, b) = (sb.git(&repo, args), sb.native(&repo, args));
        assert_eq!(
            (a.status.code(), a.stdout, a.stderr),
            (b.status.code(), b.stdout, b.stderr),
            "{args:?}"
        );
    }
}

/// 工作区与仓库不在同一卷：正常检出，只带入小文件。用 `COWWT_TEST_OTHER_DIR` 指定另一卷。
#[test]
fn target_on_another_volume() {
    let Some(other) = std::env::var_os("COWWT_TEST_OTHER_DIR") else {
        return;
    };
    let other = tempfile::tempdir_in(other).unwrap();
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "S=1");
    write(&repo.join("node_modules/p/i.js"), "x");
    let wt = other.path().join("wt");
    ok(&sb.git(&repo, &["worktree", "add", wt.to_str().unwrap()]));
    assert_eq!(sb.status(&wt), "");
    assert_eq!(read(&wt.join(".env")), "S=1");
    assert!(!wt.join("node_modules").exists());
}

/// 源暂存了还没有提交的属性文件：它的磁盘内容按那份规则检出，不能带到新工作区。
#[test]
fn staged_attributes_do_not_leak() {
    for rule in ["*.txt working-tree-encoding=UTF-16", "*.txt text eol=crlf"] {
        for committed in [false, true] {
            let sb = Sandbox::new();
            let repo = sb.repo("repo");
            let attributes = repo.join(".gitattributes");
            if committed {
                // 反过来：提交里有，源的暂存区里删掉了。
                write(&attributes, &format!("{rule}\n"));
                ok(&sb.native(&repo, &["add", ".gitattributes"]));
                ok(&sb.native(&repo, &["commit", "-qm", "attributes"]));
                ok(&sb.native(&repo, &["rm", "-q", "--cached", ".gitattributes"]));
                std::fs::remove_file(&attributes).unwrap();
            } else {
                write(&attributes, &format!("{rule}\n"));
                ok(&sb.native(&repo, &["add", ".gitattributes"]));
            }
            std::fs::remove_file(repo.join("a.txt")).unwrap();
            ok(&sb.native(&repo, &["checkout-index", "-f", "a.txt"]));
            ok(&sb.native(&repo, &["update-index", "-q", "--refresh"]));
            // 部分 git 只比较到秒。
            std::thread::sleep(std::time::Duration::from_millis(1100));
            ok(&sb.native(&repo, &["update-index", "--force-write-index"]));
            ok(&sb.native(&repo, &["worktree", "add", "--detach", "../native"]));
            ok(&sb.git(&repo, &["worktree", "add", "--detach", "../plain"]));
            ok(&sb.cowwt(&repo, &["add", "--verify", "--detach", "../verified"]));
            let want = snapshot(&sb.root.join("native"));
            assert_ne!(
                std::fs::read(repo.join("a.txt")).unwrap(),
                want["a.txt"].1,
                "源的内容应当不同"
            );
            for name in ["plain", "verified"] {
                let wt = sb.root.join(name);
                assert!(snapshot(&wt) == want, "{rule} {committed} {name}");
                assert_eq!(sb.status(&wt), "");
            }
        }
    }
}

/// 不使用符号链接的仓库里，链接应当检出成普通文件。
#[cfg(unix)]
#[test]
fn symlinks_disabled() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let disable: &[&str] = &["-c", "core.symlinks=false"];
    let check = |extra: &[&str], name: &str| {
        let run = |how: &str, bin: fn(&Sandbox, &std::path::Path, &[&str]) -> _| {
            let at = format!("../{name}-{how}");
            let mut args = extra.to_vec();
            args.extend(["worktree", "add", "--detach", &at]);
            let out: std::process::Output = bin(&sb, &repo, &args);
            ok(&out);
            snapshot(&sb.root.join(&at[3..]))
        };
        let want = run("native", |sb, dir, args| sb.native(dir, args));
        let got = run("cowwt", |sb, dir, args| sb.git(dir, args));
        assert!(got == want, "{name}");
        assert!(want["link"].0.starts_with("file"), "{:?}", want["link"]);
    };
    check(disable, "command-line");
    ok(&sb.native(&repo, &["config", "core.symlinks", "false"]));
    check(&[], "config");
}

/// git 在目标工作区里解析属性文件的相对路径。
#[test]
fn relative_attributes_file() {
    for rule in ["*.txt eol=crlf\n", "*.txt working-tree-encoding=UTF-16\n"] {
        for place in ["../attrs", "../deep/../attrs", "attrs", "/attrs"] {
            let sb = Sandbox::new();
            let repo = sb.repo("repo");
            std::fs::create_dir(sb.root.join("deep")).unwrap();
            let value = match place {
                "/attrs" => sb.root.join("attrs").display().to_string(),
                _ => place.to_owned(),
            };
            write(&sb.root.join("attrs"), rule);
            if place == "attrs" {
                write(&repo.join("attrs"), rule);
                sb.commit(&repo, "attrs");
            }
            ok(&sb.native(&repo, &["config", "core.attributesFile", &value]));
            ok(&sb.native(&repo, &["worktree", "add", "--detach", "../native"]));
            let want = snapshot(&sb.root.join("native"));
            // 第二轮时，前一轮留下的核对记录与热基线都已经存在。
            for (i, verify) in [false, true, false, true].into_iter().enumerate() {
                let path = format!("../fast{i}");
                let mut args = vec!["add", "--detach", &path];
                if verify {
                    args.insert(1, "--verify");
                }
                ok(&sb.cowwt(&repo, &args));
                let wt = sb.root.join(format!("fast{i}"));
                assert!(
                    snapshot(&wt) == want,
                    "{rule:?} {place} verify {verify} 第 {i} 次"
                );
                if i == 1 && sb.supports_cow() {
                    // 源头换成按这份规则检出的工作区。
                    ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
                }
            }
        }
    }
}

/// 过滤器看到的目录与原生 git 检出时相同。
#[test]
fn filters_run_in_the_new_worktree() {
    let show = "git rev-parse --show-toplevel; pwd; git rev-parse --git-dir; echo %f; cat";
    let mut commands = vec![show, "sh tools/smudge.sh %f"];
    if cfg!(unix) {
        commands.push("./tools/smudge.sh %f");
    }
    for smudge in commands {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        write(&repo.join(".gitattributes"), "*.gen filter=demo\n");
        write(
            &repo.join("tools/smudge.sh"),
            "#!/bin/sh\ngit rev-parse --show-toplevel; pwd; git rev-parse --git-dir; echo \"$1\"; cat\n",
        );
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(repo.join("tools/smudge.sh"), mode).unwrap();
        }
        write(&repo.join("x.gen"), "content\n");
        write(&repo.join("z dir/y.gen"), "content\n");
        sb.commit(&repo, "filtered");
        ok(&sb.native(&repo, &["config", "filter.demo.smudge", smudge]));
        ok(&sb.native(&repo, &["config", "filter.demo.clean", "sed 1,4d"]));
        ok(&sb.native(&repo, &["config", "filter.demo.required", "true"]));
        ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
        let wt = sb.root.join("wt");
        let expected = snapshot(&wt);
        let root = wt.to_string_lossy().replace('\\', "/");
        assert!(read(&wt.join("x.gen")).starts_with(&root));
        for verify in ["", "--verify"] {
            ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
            let mut args = vec!["add", "--detach", "../wt"];
            if !verify.is_empty() {
                args.insert(1, verify);
            }
            let out = sb.cowwt(&repo, &args);
            ok(&out);
            for rel in ["x.gen", "z dir/y.gen"] {
                let native = text(&expected[rel].1);
                assert_eq!(read(&wt.join(rel)), native, "{smudge} {verify}");
            }
            assert!(
                snapshot(&wt) == expected,
                "{smudge} {verify}: {}",
                text(&out.stderr)
            );
            assert_eq!(sb.status(&wt), "", "{smudge}");
        }
    }
}

/// 过滤器可以用任何方式读取已经检出的文件。原生检出时，索引中排在前面的都已就位，
/// 后面的都还没有。
#[test]
fn filters_see_the_files_checked_out_before_them() {
    let commands = [
        // 通配符、间接调用、只在有些时候存在的文件。
        "cat *.conf 2>/dev/null || echo DEFAULT; cat",
        "sh ../smudge.sh",
        "cat z.conf 2>/dev/null || echo NONE; cat",
        "find . | sort; cat",
        // 工作区自己的索引与环境。
        "git rev-parse --git-path index; echo \"$GIT_WORK_TREE,$GIT_INDEX_FILE\"; cat",
        "test -f d/a.txt && (cd d && git rev-parse --show-toplevel --show-prefix); cat",
        // 失败但不是必需的，git 使用未经过滤的内容。
        "cat a.conf; exit 3",
    ];
    for smudge in commands {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        for (rel, content) in [
            (".gitattributes", "*.gen filter=demo\n"),
            ("+first.gen", "排在属性文件之前\n"),
            ("a.conf", "seed\n"),
            ("d/a.txt", "a\n"),
            ("d/b.gen", "b\n"),
            ("d/c.txt", "c\n"),
            ("e/+x.own", "x\n"),
            ("e/.gitattributes", "*.own filter=demo\n"),
            ("e/deep/y.own", "y"),
            ("f/whole/a.txt", "a\n"),
            ("f/whole/b.txt", "b\n"),
            ("x.gen", "body\n"),
            (" lead.gen", "body\n"),
            ("empty.gen", ""),
            ("z.conf", "later\n"),
        ] {
            write(&repo.join(rel), content);
        }
        sb.commit(&repo, "filtered");
        write(&sb.root.join("smudge.sh"), "cat a.conf 2>/dev/null; cat\n");
        ok(&sb.native(&repo, &["config", "filter.demo.smudge", smudge]));
        ok(&sb.native(&repo, &["config", "filter.demo.clean", "cat"]));
        ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
        let wt = sb.root.join("wt");
        let expected = snapshot(&wt);
        for verify in [false, true] {
            ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
            let args = ["add", "--verify", "--detach", "../wt"];
            let skip = usize::from(!verify);
            let out = sb.cowwt(&repo, &[&args[..1], &args[1 + skip..]].concat());
            ok(&out);
            let got = snapshot(&wt);
            for (rel, (_, content)) in &expected {
                let mine = got.get(rel).map(|(_, c)| text(c));
                assert_eq!(mine, Some(text(content)), "{smudge} {verify} {rel}");
            }
            assert!(got == expected, "{smudge} {verify}");
        }
    }
}

/// 成功后的提示由 cowwt 代为输出，各种语言环境与标题都要与原生一致。
#[test]
fn success_message_matches_native() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let messages = ["", "标题 %h", "one\ntwo\n\nbody", "  spaces  "];
    for (i, message) in messages.into_iter().enumerate() {
        let commit = ["commit", "-q", "--allow-empty", "--allow-empty-message"];
        ok(&sb.native(&repo, &[&commit[..], &["-m", message]].concat()));
        for (locale, language) in [
            ("C", ""),
            ("en_US.UTF-8", ""),
            ("zh_CN.UTF-8", ""),
            ("", "zh"),
        ] {
            let run = |bypass: bool, at: &str| {
                let mut cmd = std::process::Command::new(if bypass {
                    cowwt_git_shim::find_real_git().unwrap()
                } else {
                    sb.shims()
                        .join(if cfg!(windows) { "git.exe" } else { "git" })
                });
                sb.env(&mut cmd, &repo);
                if bypass {
                    cmd.env("COWWT_BYPASS", "1");
                }
                cmd.env("LC_ALL", locale).env("LANGUAGE", language);
                let out = cmd
                    .args(["worktree", "add", "--detach", at])
                    .output()
                    .unwrap();
                text(&ok(&out).stdout)
            };
            let native = run(true, "../native");
            assert_eq!(run(false, "../ours"), native, "{i} {locale} {language}");
            for at in ["../native", "../ours"] {
                ok(&sb.native(&repo, &["worktree", "remove", "--force", at]));
            }
        }
    }
}
