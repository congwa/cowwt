//! 特殊情况矩阵：每一种情况都对新建、补缓存、去重、更新热基线、移除各测一次，
//! 与它无关的内容必须照常完成。

mod common;
use common::*;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;

/// 哪一种情况都不影响的缓存。
const PLAIN: &str = ".next";
const CACHES: [&str; 4] = [PLAIN, "node_modules", "packages/a/node_modules", "target"];

struct Quirk {
    /// 在来源里制造这种情况；这台机器上做不到时返回 `false`。
    apply: fn(&Sandbox, &Path) -> bool,
    /// 恢复原样，让测试能检查与清理。
    undo: fn(&Path),
    /// 主工作区里的改动，在来源建立之后提交，因此只影响目标。
    target: fn(&Sandbox, &Path),
    /// 因此带不过来的缓存。
    lost: &'static [&'static str],
}

impl Quirk {
    const NONE: Self = Self {
        apply: |_, _| true,
        undo: |_| (),
        target: |_, _| (),
        lost: &[],
    };
}

fn fill_cache(root: &Path, name: &str) {
    cache(root, name, "source");
    write(
        &root.join(name).join("pkg/lib/index.js"),
        &name.repeat(4000),
    );
    aged(&root.join(name), 60);
}

/// 主工作区里没有缓存，来源 `wt` 是仍在旧提交上的另一个工作区。
fn stage(sb: &Sandbox, quirk: &Quirk) -> (Staged, bool) {
    let repo = sb.repo("repo");
    write(
        &repo.join(".gitignore"),
        "node_modules/\n.next/\ntarget/\n.env.local\n",
    );
    write(&repo.join("packages/a/a.txt"), "a");
    write(&repo.join("packages/b/b.txt"), "b");
    sb.commit(&repo, "packages");
    ok(&sb.native(&repo, &["worktree", "add", "../wt"]));
    let wt = sb.root.join("wt");
    for name in CACHES {
        fill_cache(&wt, name);
    }
    write(&wt.join(".env.local"), "S=1\n");
    (quirk.target)(sb, &repo);
    let applied = (quirk.apply)(sb, &wt);
    settle();
    (Staged { repo, wt }, applied)
}

struct Staged {
    repo: std::path::PathBuf,
    wt: std::path::PathBuf,
}

/// `root` 是新工作区，或新的一代热基线。
fn check(sb: &Sandbox, at: &Staged, root: &Path, quirk: &Quirk) {
    assert_eq!(from(root, PLAIN).as_deref(), Some("source"));
    for name in CACHES {
        let expected = !quirk.lost.contains(&name);
        assert_eq!(root.join(name).join("from").exists(), expected, "{name}");
    }
    let file = "src/m3/f3.txt";
    assert!(sb.cloned(&at.wt.join(file), &root.join(file)));
    assert_eq!(read(&root.join("src/m1/f1.txt")), "file 1\n".repeat(2000));
}

/// 新工作区与原生的完全一样，并且里面的内容都能改、能删。
fn check_new(sb: &Sandbox, at: &Staged, quirk: &Quirk) {
    let new = sb.root.join("new");
    check(sb, at, &new, quirk);
    assert_eq!(sb.status(&new), "");
    ok(&sb.native(&at.repo, &["worktree", "remove", "--force", "../new"]));
    assert!(!new.exists());
}

fn quiet(out: &std::process::Output) {
    let said = log(ok(out));
    assert!(!said.contains("警告"), "{said}");
}

/// 每种命令各用一个新的仓库。
fn matrix(quirk: &Quirk) {
    let with = |run: &dyn Fn(&Sandbox, &Staged)| {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let (at, applied) = stage(&sb, quirk);
        if applied {
            run(&sb, &at);
        }
        (quirk.undo)(&at.wt);
        (quirk.undo)(&at.repo);
    };
    // add
    with(&|sb, at| {
        let out = sb.git(&at.repo, &["worktree", "add", "../new"]);
        (quirk.undo)(&at.wt);
        quiet(&out);
        check_new(sb, at, quirk);
    });
    // fill
    with(&|sb, at| {
        ok(&sb.native(&at.repo, &["worktree", "add", "../new"]));
        let out = sb.cowwt(&sb.root.join("new"), &["hook", "cursor"]);
        (quirk.undo)(&at.wt);
        quiet(&out);
        let new = sb.root.join("new");
        // 源码是原生 git 写出的，这里只看缓存。
        for name in CACHES {
            let expected = !quirk.lost.contains(&name);
            assert_eq!(new.join(name).join("from").exists(), expected, "{name}");
        }
        assert_eq!(sb.status(&new), "");
        ok(&sb.native(&at.repo, &["worktree", "remove", "--force", "../new"]));
    });
    // compact
    with(&|sb, at| {
        (quirk.undo)(&at.wt);
        for name in [PLAIN, "node_modules"] {
            fill_cache(&at.repo, name);
        }
        let before = snapshot(&at.wt);
        assert!((quirk.apply)(sb, &at.wt));
        let out = sb.cowwt(&at.repo, &["compact", "--fast", "../wt"]);
        (quirk.undo)(&at.wt);
        // 处理不了的文件会列出来，并以 1 退出。
        assert!(matches!(out.status.code(), Some(0 | 1)), "{}", log(&out));
        assert!(snapshot(&at.wt) == before, "去重改变了内容");
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            for rel in ["src/m3/f3.txt", ".next/pkg/lib/index.js"] {
                assert!(sb.cloned(&at.repo.join(rel), &at.wt.join(rel)), "{rel}");
            }
        }
    });
    // baseline refresh
    with(&|sb, at| {
        let args = ["baseline", "refresh", "--from", "../wt"];
        let named = sb.cowwt(&at.repo, &args);
        let auto = sb.cowwt(&at.repo, &["baseline", "refresh"]);
        (quirk.undo)(&at.wt);
        quiet(&named);
        quiet(&auto);
        check(sb, at, &sb.kept_tree(&at.repo).unwrap(), quirk);
        sb.baseline(&at.repo, &["clear"]);
        assert!(sb.old_generations(&at.repo).is_empty());
    });
    // remove：退出码与原生的相同，移除不了的那些也一样。
    let code = std::cell::Cell::new(None);
    let args = ["worktree", "remove", "--force", "../wt"];
    with(&|sb, at| {
        code.set(sb.native(&at.repo, &args).status.code());
    });
    with(&|sb, at| {
        let is_clean = text(&sb.native(&at.wt, &["status", "--porcelain"]).stdout).is_empty();
        let out = sb.git(&at.repo, &args);
        assert_eq!(out.status.code(), code.get(), "{}", log(&out));
        assert_eq!(at.wt.exists(), code.get() != Some(0));
        if is_clean {
            assert!(sb.kept(&at.repo).contains(&PLAIN.to_owned()));
        }
    });
}

#[test]
fn nothing_special() {
    matrix(&Quirk::NONE);
}

#[cfg(target_os = "macos")]
fn flags(how: &str, root: &Path) -> bool {
    let paths = [
        "src/m1/f1.txt",
        "src/m2",
        "link",
        "node_modules/pkg/lib/index.js",
        "node_modules/pkg/lib",
        "target",
        ".env.local",
    ];
    let paths = paths.map(|rel| root.join(rel));
    let done = std::process::Command::new("/usr/bin/chflags")
        .args(["-h", how])
        .args(paths.iter().filter(|p| p.symlink_metadata().is_ok()))
        .output();
    done.unwrap().status.success()
}

#[cfg(target_os = "macos")]
#[test]
fn locked() {
    matrix(&Quirk {
        apply: |_, root| flags("uchg", root),
        undo: |root| {
            flags("nouchg", root);
        },
        ..Quirk::NONE
    });
}

#[cfg(target_os = "macos")]
#[test]
fn append_only() {
    matrix(&Quirk {
        apply: |_, root| flags("uappnd", root),
        undo: |root| {
            flags("nouappnd", root);
        },
        ..Quirk::NONE
    });
}

/// root 不受权限限制，无从测试。
#[cfg(unix)]
fn mode(root: &Path, rel: &str, mode: u32) -> bool {
    let at = root.join(rel);
    if at.exists() {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    // SAFETY: 只查询当前用户。
    unsafe { libc::geteuid() != 0 }
}

#[cfg(unix)]
#[test]
fn unreadable_tracked_directory() {
    matrix(&Quirk {
        apply: |_, root| mode(root, "src/m1", 0),
        undo: |root| {
            mode(root, "src/m1", 0o755);
        },
        ..Quirk::NONE
    });
}

#[cfg(unix)]
#[test]
fn unreadable_cache_directory() {
    matrix(&Quirk {
        apply: |_, root| mode(root, "node_modules/pkg", 0),
        undo: |root| {
            mode(root, "node_modules/pkg", 0o755);
        },
        lost: &["node_modules"],
        ..Quirk::NONE
    });
}

#[cfg(unix)]
#[test]
fn unreadable_files() {
    const FILES: [&str; 3] = ["src/m1/f1.txt", ".env.local", "target/pkg/lib/index.js"];
    matrix(&Quirk {
        apply: |_, root| FILES.iter().all(|rel| mode(root, rel, 0)),
        undo: |root| {
            FILES.iter().for_each(|rel| {
                mode(root, rel, 0o644);
            })
        },
        lost: &["target"],
        ..Quirk::NONE
    });
}

#[test]
fn parent_directory_is_gone_in_the_target() {
    matrix(&Quirk {
        target: |sb, repo| {
            std::fs::remove_dir_all(repo.join("packages/a")).unwrap();
            sb.commit(repo, "gone");
        },
        lost: &["packages/a/node_modules"],
        ..Quirk::NONE
    });
}

#[test]
fn parent_directory_is_a_file_in_the_target() {
    matrix(&Quirk {
        target: |sb, repo| {
            std::fs::remove_dir_all(repo.join("packages/a")).unwrap();
            write(&repo.join("packages/a"), "file");
            sb.commit(repo, "file");
        },
        lost: &["packages/a/node_modules"],
        ..Quirk::NONE
    });
}

#[cfg(unix)]
#[test]
fn parent_directory_is_a_link_in_the_target() {
    matrix(&Quirk {
        target: |sb, repo| {
            std::fs::remove_dir_all(repo.join("packages/a")).unwrap();
            link(Path::new("b"), &repo.join("packages/a"));
            sb.commit(repo, "link");
        },
        lost: &["packages/a/node_modules"],
        ..Quirk::NONE
    });
}

#[test]
fn parent_directory_is_a_submodule_in_the_target() {
    matrix(&Quirk {
        target: |sb, repo| {
            let inner = sb.repo("inner");
            ok(&sb.native(repo, &["rm", "-rq", "packages/a"]));
            let url = inner.to_str().unwrap();
            let args = ["submodule", "add", "-q", url, "packages/a"];
            ok(&sb.native(repo, &args));
            sb.commit(repo, "submodule");
        },
        lost: &["packages/a/node_modules"],
        ..Quirk::NONE
    });
}

/// 磁盘上的写法只有大小写与索引不同，git 照常认为已跟踪。
#[cfg(any(target_os = "macos", windows))]
#[test]
fn names_that_differ_only_in_case() {
    matrix(&Quirk {
        apply: |sb, root| {
            for (from, to) in [("src/m1/f1.txt", "src/m1/F1.TXT"), ("src/m2", "src/M2")] {
                let tmp = root.join(format!("{from}.tmp"));
                if root.join(from).exists() {
                    std::fs::rename(root.join(from), &tmp).unwrap();
                    std::fs::rename(&tmp, root.join(to)).unwrap();
                }
            }
            // 区分大小写的卷上这是真的改名。
            sb.status(root).is_empty()
        },
        ..Quirk::NONE
    });
}

/// 套接字与管道只跳过它自己，不影响那一项缓存。
#[cfg(unix)]
#[test]
fn special_files_in_a_cache() {
    matrix(&Quirk {
        apply: |sb, root| {
            use std::os::unix::ffi::OsStrExt;
            let pipe = root.join("target/pipe");
            let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            // SAFETY: 路径以零结尾。
            unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
            // 套接字的路径不能太长，先在别处建立。
            let short = sb.root.join("s");
            if std::os::unix::net::UnixListener::bind(&short).is_ok() {
                std::fs::rename(&short, root.join("node_modules/socket")).unwrap();
                finish_install(&root.join("node_modules"));
            }
            pipe.symlink_metadata().is_ok()
        },
        undo: |root| {
            for rel in ["target/pipe", "node_modules/socket"] {
                let _ = std::fs::remove_file(root.join(rel));
            }
        },
        ..Quirk::NONE
    });
}

/// 任何用户都打不开一个目录，包括 root。
fn unopenable(path: &Path) {
    let _ = std::fs::remove_file(path);
    std::fs::create_dir_all(path).unwrap();
}

/// 每一个锁文件都打不开：放弃各自保护的那一部分，用户执行的 git 命令照常完成。
#[test]
fn locks_that_cannot_be_opened() {
    type Place = fn(&Sandbox, &Path) -> std::path::PathBuf;
    let locks: [(&str, Place); 5] = [
        ("transactions", |_, repo| repo.join(".git/cowwt.lock")),
        ("registrations", |_, repo| {
            repo.join(".git/cowwt/worktrees.lock")
        }),
        ("rebuild", |_, repo| repo.join(".git/cowwt/baseline.lock")),
        ("generation", |sb, repo| {
            let tree = sb.kept_tree(repo).unwrap();
            tree.parent().unwrap().with_extension("pin")
        }),
        ("repositories", |sb, _| sb.home.join(".cowwt/repos.lock")),
    ];
    std::thread::scope(|scope| {
        for (what, lock) in locks {
            scope.spawn(move || {
                let sb = Sandbox::new();
                if !sb.supports_cow() {
                    return;
                }
                let repo = sb.repo("repo");
                cache(&repo, "node_modules", "main");
                sb.baseline(&repo, &["refresh"]);
                for name in ["wt", "asked"] {
                    let wt = sb.add(&repo, name);
                    install(&wt, "node_modules", name);
                }
                write(&repo.join("b.txt"), "b");
                sb.commit(&repo, "b");
                let lock = lock(&sb, &repo);
                let pin = lock.with_file_name(format!(
                    "{}.pin",
                    lock.file_stem().unwrap().to_string_lossy()
                ));
                unopenable(if what == "generation" { &pin } else { &lock });

                let new = sb.add(&repo, "new");
                assert_eq!(sb.status(&new), "", "{what}");
                assert_eq!(read(&new.join("a.txt")), "alpha\n");
                ok(&sb.native(&repo, &["worktree", "add", "../filled"]));
                let filled = sb.root.join("filled");
                let out = sb.cowwt(&filled, &["hook", "cursor"]);
                ok(&out);
                assert_eq!(sb.status(&filled), "", "{what}");
                let _ = sb.cowwt(&repo, &["compact", "--fast", "../filled"]);
                assert_eq!(sb.status(&filled), "", "{what}");

                let needs = what == "rebuild" || what == "transactions";
                let out = sb.cowwt(&repo, &["remove", "--warm", "../asked"]);
                assert_eq!(out.status.success(), !needs, "{what}: {}", log(&out));
                assert_eq!(sb.root.join("asked").exists(), needs, "{what}");
                ok(&sb.git(&repo, &["worktree", "remove", "../wt"]));
                assert!(!sb.root.join("wt").exists(), "{what}");
                let out = sb.cowwt(&repo, &["baseline", "refresh"]);
                assert_eq!(out.status.success(), !needs, "{what}: {}", log(&out));
            });
        }
    });
}

/// 仓库的状态目录只读：没有加速，结果与原生 git 相同。
#[cfg(unix)]
#[test]
fn a_read_only_state_directory() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let wt = sb.add(&repo, "wt");
    cache(&wt, "node_modules", "source");
    let state = sb.state(&repo);
    std::fs::create_dir_all(&state).unwrap();
    if !mode(&repo, ".git/cowwt", 0o555) {
        return;
    }
    let new = sb.add(&repo, "new");
    assert_eq!(sb.status(&new), "");
    ok(&sb.native(&repo, &["worktree", "add", "../filled"]));
    ok(&sb.cowwt(&sb.root.join("filled"), &["hook", "cursor"]));
    assert_eq!(sb.status(&sb.root.join("filled")), "");
    let _ = sb.cowwt(&repo, &["compact", "--fast", "../wt"]);
    assert_eq!(sb.status(&wt), "");
    assert!(!sb.cowwt(&repo, &["baseline", "refresh"]).status.success());
    ok(&sb.git(&repo, &["worktree", "remove", "../wt"]));
    assert!(!wt.exists());
    mode(&repo, ".git/cowwt", 0o755);
}

/// 缓存放在另一个卷上：只有它带不过来。
#[cfg(target_os = "macos")]
#[test]
fn a_cache_on_another_volume() {
    // 卷在 `undo` 时卸下，所以放在这里而不是闭包里。
    static MOUNTED: std::sync::Mutex<Option<Volume>> = std::sync::Mutex::new(None);
    matrix(&Quirk {
        apply: |sb, root| {
            let at = root.join("target");
            std::fs::remove_dir_all(&at).unwrap();
            std::fs::create_dir(&at).unwrap();
            let image = sb.root.join("other.dmg");
            let _ = std::fs::remove_file(&image);
            let volume = Volume::mount(&image, &at);
            if volume.is_some() {
                write(&at.join("from"), "elsewhere");
            }
            let mut mounted = MOUNTED.lock().unwrap();
            *mounted = volume;
            mounted.is_some()
        },
        undo: |root| {
            if MOUNTED.lock().unwrap().take().is_some() {
                // 卸下之后换成普通目录，去重前后可以比较。
                cache(root, "target", "source");
                write(
                    &root.join("target/pkg/lib/index.js"),
                    &"target".repeat(4000),
                );
            }
        },
        lost: &["target"],
        ..Quirk::NONE
    });
}

/// 来源在另一个卷上，不能共享，命令照常完成。
#[cfg(target_os = "macos")]
#[test]
fn worktrees_on_different_volumes() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    let at = sb.root.join("volume");
    std::fs::create_dir(&at).unwrap();
    let Some(_volume) = Volume::mount(&sb.root.join("other.dmg"), &at) else {
        return;
    };
    let far = at.join("far");
    let path = far.to_str().unwrap();
    ok(&sb.git(&repo, &["worktree", "add", path]));
    assert_eq!(sb.status(&far), "");
    cache(&far, "node_modules", "far");
    let new = sb.add(&repo, "new");
    assert!(!new.join("node_modules").exists());
    assert_eq!(sb.status(&new), "");
    ok(&sb.cowwt(&new, &["hook", "cursor"]));
    assert!(!new.join("node_modules").exists());
    // 无法共享的那一个会报告出来，不影响内容。
    let out = sb.cowwt(&repo, &["compact", "--fast", "--all"]);
    assert!(log(&out).contains("无法写时复制"), "{}", log(&out));
    assert_eq!(sb.status(&far), "");
    let out = sb.cowwt(&repo, &["remove", "--warm", path]);
    assert!(!out.status.success() && far.exists(), "{}", log(&out));
    let out = sb.git(&repo, &["worktree", "remove", path]);
    assert_eq!(log(ok(&out)), "");
    assert!(!far.exists());
}

// ---------- 各种情况的细节 ----------

/// 缓存里读不了的目录只跳过它自己，其余照常处理，并指出是哪一个。
#[cfg(unix)]
#[test]
fn an_unreadable_cache_directory_does_not_stop_compact() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (repo, wt) = separate(&sb);
    for root in [&repo, &wt] {
        for name in ["open/a.js", "theirs/b.js", "ours/c.js"] {
            write(&root.join("node_modules").join(name), &name.repeat(4000));
        }
    }
    let (theirs, ours) = (
        repo.join("node_modules/theirs"),
        wt.join("node_modules/ours"),
    );
    let mode = |m| std::fs::Permissions::from_mode(m);
    for dir in [&theirs, &ours] {
        std::fs::set_permissions(dir, mode(0o000)).unwrap();
    }
    let out = sb.cowwt(&repo, &["compact", "--fast", wt.to_str().unwrap()]);
    for dir in [&theirs, &ours] {
        std::fs::set_permissions(dir, mode(0o755)).unwrap();
    }
    let said = log(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    if cfg!(target_os = "macos") {
        assert!(said.contains("新共享 41 个文件"), "{said}");
    }
    for dir in [&theirs, &ours] {
        let line = format!("无法读取，已跳过: {}", dir.display());
        assert!(said.contains(&line), "{said}");
    }
    assert_eq!(sb.status(&wt), "");
}

/// 挂在工作区里的另一个卷。
#[cfg(target_os = "macos")]
struct Volume(PathBuf);

#[cfg(target_os = "macos")]
impl Volume {
    /// 在 `at` 上挂一个新的 APFS 卷；机器不允许时返回 `None`。
    fn mount(image: &Path, at: &Path) -> Option<Self> {
        // 系统的磁盘映像服务偶尔不响应，不能让整套测试等下去。
        let run = |args: &[&str]| {
            let mut tool = std::process::Command::new("/usr/bin/hdiutil")
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let limit = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                if let Some(status) = tool.try_wait().ok()? {
                    return status.success().then_some(());
                }
                if std::time::Instant::now() > limit {
                    let _ = tool.kill();
                    let _ = tool.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let run = |args: &[&str]| run(args).is_some();
        let (image, at) = (image.to_str().unwrap(), at.to_str().unwrap());
        let made = run(&[
            "create", "-quiet", "-size", "20m", "-fs", "APFS", "-volname", "cowwt", image,
        ]);
        (made && run(&["attach", "-quiet", "-nobrowse", "-mountpoint", at, image]))
            .then(|| Self(at.into()))
    }
}

#[cfg(target_os = "macos")]
impl Drop for Volume {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.0)
            .output();
    }
}

/// 缓存放在另一个卷上（例如内存盘）时无法共享，但这不是错误。
#[cfg(target_os = "macos")]
#[test]
fn a_cache_on_another_volume_is_not_an_error() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let (repo, wt) = separate(&sb);
    let (theirs, ours) = (repo.join("node_modules"), wt.join("node_modules"));
    std::fs::create_dir(&ours).unwrap();
    let Some(volume) = Volume::mount(&sb.root.join("other.dmg"), &ours) else {
        return;
    };
    for root in [&theirs, &ours] {
        for i in 0..5 {
            write(
                &root.join(format!("pkg/m{i}.js")),
                &format!("{i}").repeat(30000),
            );
        }
    }
    let out = sb.cowwt(&repo, &["compact", "--fast", wt.to_str().unwrap()]);
    let said = log(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("新共享 40 个文件"), "{said}");
    assert!(said.contains("不支持 5 个"), "{said}");
    assert!(!said.contains("os error"), "{said}");
    for i in 0..5 {
        let name = format!("pkg/m{i}.js");
        assert_eq!(read(&ours.join(&name)), read(&theirs.join(&name)));
    }
    let left = std::fs::read_dir(sb.state(&repo).join("txn"));
    assert_eq!(left.into_iter().flatten().count(), 0);
    drop(volume);
}

/// 已跟踪的目录读不了时同样只跳过它自己，并指出是哪一个；在参考工作区里也不例外。
#[cfg(unix)]
#[test]
fn an_unreadable_tracked_directory_does_not_stop_compact() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (repo, wt) = separate(&sb);
    let mode = |m| std::fs::Permissions::from_mode(m);
    // 第二次处理的是第一次跳过的那 8 个；参考工作区里读不了的，这边早已共享。
    for (dir, shared) in [(wt.join("src/m1"), 32), (repo.join("src/m2"), 8)] {
        std::fs::set_permissions(&dir, mode(0o000)).unwrap();
        let out = sb.cowwt(&repo, &["compact", "--fast", "--all"]);
        std::fs::set_permissions(&dir, mode(0o755)).unwrap();
        let said = log(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        let line = format!("无法读取，已跳过: {}", dir.display());
        assert_eq!(said.matches(&line).count(), 1, "{said}");
        if cfg!(target_os = "macos") {
            let line = format!("新共享 {shared} 个文件");
            assert!(said.contains(&line), "{said}");
        }
    }
    assert_eq!(sb.status(&wt), "");
}

/// 锁文件打不开（主目录只读、文件属于别的用户）不等于有人占着：去重不能为此一直等下去。
#[cfg(unix)]
#[test]
fn compact_does_not_wait_for_locks_it_cannot_open() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let repo = sb.repo("repo");
    for name in ["a", "b", "c"] {
        ok(&sb.native(
            &repo,
            &["worktree", "add", "--detach", &format!("../{name}")],
        ));
    }
    settle();
    // 各运行一次，留下排队用的锁文件与前台标记。
    ok(&sb.cowwt(&repo, &["compact", "--fast", "../a"]));
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../d"]));
    let run = sb.home.join(".cowwt/run");
    let files = |wanted: &str| -> Vec<std::path::PathBuf> {
        let all = std::fs::read_dir(&run).unwrap().flatten();
        all.map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(wanted))
            .collect()
    };
    for (wanted, args, tree) in [
        ("compact-", &["compact", "--fast", "../b"][..], "b"),
        ("foreground", &["compact", "../c"][..], "c"),
    ] {
        let locks = files(wanted);
        assert!(!locks.is_empty(), "{wanted}");
        for lock in &locks {
            std::fs::set_permissions(lock, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        let mut cmd = std::process::Command::new(EXE);
        sb.env(&mut cmd, &repo);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let started = std::time::Instant::now();
        let finished = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if started.elapsed() > std::time::Duration::from_secs(60) {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        if !finished {
            child.kill().unwrap();
        }
        let out = child.wait_with_output().unwrap();
        for lock in &locks {
            std::fs::set_permissions(lock, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(finished, "{wanted}: 一直在等待");
        let said = text(&ok(&out).stdout);
        assert!(said.contains("新共享 40 个文件"), "{said}");
        assert_eq!(sb.status(&sb.root.join(tree)), "");
    }
}

/// 源里带“已锁定”标志的文件：克隆会把标志带过来，那样的文件装不进去，也删不掉。
#[cfg(target_os = "macos")]
#[test]
fn locked_source_files_do_not_break_a_new_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/pkg/index.js"), &"x".repeat(9000));
    let locked = [
        repo.join("src/m1/f1.txt"),
        repo.join("node_modules/pkg/index.js"),
    ];
    let flags = |how: &str| {
        let done = std::process::Command::new("/usr/bin/chflags")
            .arg(how)
            .args(&locked)
            .status()
            .unwrap();
        assert!(done.success());
    };
    flags("uchg");
    let wt = sb.root.join("wt");
    let out = sb.git(&repo, &["worktree", "add", "-b", "w", wt.to_str().unwrap()]);
    flags("nouchg");
    let said = text(&ok(&out).stdout) + &text(&out.stderr);
    assert!(!said.contains("警告"), "{said}");
    assert_eq!(sb.status(&wt), "");
    for path in &locked {
        let copy = wt.join(path.strip_prefix(&repo).unwrap());
        assert_eq!(read(&copy), read(path));
        // 新文件可以照常修改和删除。
        std::fs::write(&copy, "edited").unwrap();
    }
    assert!(sb.cloned(&repo.join("src/m2/f2.txt"), &wt.join("src/m2/f2.txt")));
    let stray = std::fs::read_dir(&sb.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".cowwt-"))
        .count();
    assert_eq!(stray, 0);
    ok(&sb.git(
        &repo,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    ));
    assert!(!wt.exists());
}

/// 带“已锁定”标志的文件夹、链接和 `.env`：副本是新的，不能把标志带过来，否则里面建不了
/// 文件，整个工作区也删不掉。
#[cfg(target_os = "macos")]
#[test]
fn locked_folders_and_links_do_not_lock_a_new_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(
        &repo.join("node_modules/pkg/lib/index.js"),
        &"x".repeat(9000),
    );
    write(&repo.join(".venv/bin/tool"), &"y".repeat(9000));
    write(&repo.join(".env"), "SECRET=1\n");
    std::os::unix::fs::symlink("lib/index.js", repo.join("node_modules/pkg/main")).unwrap();
    let locked = [
        repo.join("src/m1"),
        repo.join("link"),
        repo.join("node_modules/pkg/lib"),
        repo.join("node_modules/pkg/main"),
        repo.join(".venv"),
        repo.join(".env"),
    ];
    let flags = |how: &str| {
        let done = std::process::Command::new("/usr/bin/chflags")
            .args(["-h", how])
            .args(&locked)
            .status()
            .unwrap();
        assert!(done.success());
    };
    let stray = || {
        std::fs::read_dir(&sb.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".cowwt-"))
            .count()
    };
    flags("uchg");
    let wt = sb.root.join("wt");
    let out = sb.git(&repo, &["worktree", "add", "-b", "w", wt.to_str().unwrap()]);
    // 热基线的旧版本同样要能清掉。
    let first = sb.cowwt(&repo, &["baseline", "refresh"]);
    let second = sb.cowwt(&repo, &["baseline", "refresh"]);
    let warm = sb.git(&repo, &["worktree", "add", "-b", "w2", "../wt2"]);
    flags("nouchg");
    for out in [&out, &first, &second, &warm] {
        let said = text(&ok(out).stdout) + &text(&out.stderr);
        assert!(!said.contains("警告"), "{said}");
    }
    for wt in [&wt, &sb.root.join("wt2")] {
        assert_eq!(sb.status(wt), "");
        for path in &locked {
            let copy = wt.join(path.strip_prefix(&repo).unwrap());
            let meta = copy.symlink_metadata().unwrap();
            assert_eq!(
                std::os::darwin::fs::MetadataExt::st_flags(&meta) & 0x6,
                0,
                "{}",
                copy.display()
            );
            if meta.is_dir() {
                // 新文件夹里可以照常建文件。
                std::fs::write(copy.join("new"), "x").unwrap();
            }
        }
        assert_eq!(read(&wt.join(".env")), "SECRET=1\n");
        assert_eq!(
            std::fs::read_link(wt.join("node_modules/pkg/main")).unwrap(),
            Path::new("lib/index.js")
        );
        ok(&sb.git(
            &repo,
            &["worktree", "remove", "--force", wt.to_str().unwrap()],
        ));
        assert!(!wt.exists());
    }
    assert_eq!(stray(), 0);
    let out = sb.cowwt(&repo, &["uninstall"]);
    let said = text(&ok(&out).stdout) + &text(&out.stderr);
    assert!(!said.contains("未能"), "{said}");
    assert_eq!(stray(), 0);
}

/// 源里有读不了的已跟踪目录时，只有它自己交给 git 写出，`.env` 与缓存照常带入。
#[cfg(unix)]
#[test]
fn an_unreadable_source_directory_does_not_cost_the_caches() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/pkg/index.js"), &"x".repeat(9000));
    write(&repo.join(".env"), "SECRET=1\n");
    let dir = repo.join("src/m1");
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(&dir, mode(0o000)).unwrap();
    let wt = sb.root.join("wt");
    let out = sb.git(&repo, &["worktree", "add", "-b", "w", wt.to_str().unwrap()]);
    std::fs::set_permissions(&dir, mode(0o755)).unwrap();
    let said = text(&ok(&out).stdout) + &text(&out.stderr);
    assert!(!said.contains("警告"), "{said}");
    assert_eq!(sb.status(&wt), "");
    assert_eq!(read(&wt.join(".env")), "SECRET=1\n");
    assert!(wt.join("node_modules/pkg/index.js").exists());
    // 读得了的目录照常克隆，读不了的那个由 git 写出，内容同样正确。
    assert!(sb.cloned(&repo.join("src/m2/f2.txt"), &wt.join("src/m2/f2.txt")));
    assert_eq!(
        read(&wt.join("src/m1/f1.txt")),
        read(&repo.join("src/m1/f1.txt"))
    );
}

/// 文件系统不区分文件名的大小写与 Unicode 规范化形式：磁盘上的写法与索引不同的文件，
/// git 照常认为已跟踪，新建与去重也要照常共享，新工作区里用索引里的名字。
#[cfg(target_os = "macos")]
#[test]
fn names_spelled_differently_on_disk_are_still_shared() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    // “é” 的分解形式：e 加组合用的重音符。索引里记的是合成形式。
    let (split, joined) = ("cafe\u{301}", "caf\u{e9}");
    let body = "accent\n".repeat(2000);
    write(&repo.join(split).join("re\u{301}sume\u{301}.txt"), &body);
    sb.commit(&repo, "accents");
    let tracked = text(&ok(&sb.native(&repo, &["ls-files", "-z", "--", joined])).stdout);
    if tracked.is_empty() {
        // 这里的 git 没有按合成形式记录，无从构造这种差别。
        return;
    }
    // 只改大小写：目录和文件各一个。
    for (from, to) in [("src/m1/f1.txt", "src/m1/F1.TXT"), ("src/m2", "src/M2")] {
        let tmp = repo.join(format!("{from}.tmp"));
        std::fs::rename(repo.join(from), &tmp).unwrap();
        std::fs::rename(&tmp, repo.join(to)).unwrap();
    }
    if !sb.status(&repo).is_empty() {
        // 区分大小写的卷上这是真的改名。
        return;
    }
    settle();
    let names = |dir: &Path| -> Vec<Vec<u8>> {
        let mut all: Vec<Vec<u8>> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().as_bytes().to_vec())
            .collect();
        all.sort();
        all
    };
    let check = |wt: &Path| {
        assert_eq!(sb.status(wt), "");
        let accent = format!("{joined}/r\u{e9}sum\u{e9}.txt");
        for rel in ["src/m1/f1.txt", "src/m2/f2.txt", "src/m3/f3.txt", &accent] {
            assert!(sb.cloned(&repo.join(rel), &wt.join(rel)), "{rel}");
        }
        // 新工作区里是索引里的写法。
        assert!(names(wt).contains(&OsStr::new(joined).as_bytes().to_vec()));
        assert!(names(&wt.join("src")).contains(&b"m2".to_vec()));
        assert!(names(&wt.join("src/m1")).contains(&b"f1.txt".to_vec()));
    };
    let wt = sb.root.join("wt");
    ok(&sb.git(&repo, &["worktree", "add", "-b", "w", wt.to_str().unwrap()]));
    check(&wt);
    // 由原生 git 建出来的工作区，去重时同样能配上对。
    let plain = sb.root.join("plain");
    ok(&sb.native(
        &repo,
        &["worktree", "add", "-b", "p", plain.to_str().unwrap()],
    ));
    settle();
    let out = sb.cowwt(&repo, &["compact", "--fast", plain.to_str().unwrap()]);
    let said = text(&ok(&out).stdout);
    assert!(said.contains("新共享 41 个文件"), "{said}");
    check(&plain);
}

/// `.env` 与缓存只是顺带带入：读不了时跳过，不输出提示，也不影响新工作区。
#[cfg(unix)]
#[test]
fn caches_that_cannot_be_read_are_skipped_quietly() {
    let sb = Sandbox::new();
    if !sb.supports_cow() || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join("node_modules/pkg/index.js"), "x");
    write(&repo.join(".env"), "SECRET=1\n");
    let hidden = [repo.join(".env"), repo.join("node_modules/pkg")];
    for path in &hidden {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let wt = sb.root.join("wt");
    let out = sb.git(&repo, &["worktree", "add", "-b", "w", wt.to_str().unwrap()]);
    std::fs::set_permissions(&hidden[0], std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&hidden[1], std::fs::Permissions::from_mode(0o755)).unwrap();
    let said = text(&ok(&out).stdout) + &text(&out.stderr);
    assert!(!said.contains("警告"), "{said}");
    assert_eq!(sb.status(&wt), "");
    assert!(!wt.join(".env").exists() && !wt.join("node_modules").exists());
}

/// 带着缓存的目录在默认分支上改成了指向仓库外面的符号链接：不碰链接那一头的任何东西，
/// 其余的缓存照常带入，热基线也照常更新。
#[cfg(unix)]
#[test]
fn a_directory_that_became_a_symlink_is_not_followed() {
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
