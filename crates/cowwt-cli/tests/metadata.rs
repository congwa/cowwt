//! 去重前后，除了数据块变为共享，文件的一切都应当保持不变。

mod common;

use common::*;
use std::path::Path;

/// 用系统命令读取元数据，不依赖被测代码。
#[cfg(target_os = "macos")]
fn describe(path: &Path) -> String {
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{program}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    // provenance 由系统自行写入，不属于用户的数据。
    let attributes: String = run("xattr", &["-l"])
        .lines()
        .filter(|l| !l.contains("com.apple.provenance"))
        .collect();
    let acl = run("ls", &["-leO"]);
    let stat = run("stat", &["-f", "%Sp %u %g %z %Fm %FB %Sf %l"]);
    format!("{attributes}\n{acl}\n{stat}")
}

#[cfg(target_os = "macos")]
#[test]
fn compact_preserves_every_attribute() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let wt = sb.root.join("wt");
    let sh = |script: &str| {
        let out = std::process::Command::new("sh")
            .args(["-ec", script])
            .current_dir(&sb.root)
            .output()
            .unwrap();
        ok(&out);
    };
    sh("cd wt/src
        xattr -w user.tag target m0/f0.txt
        xattr -w com.apple.metadata:note target m0/f5.txt
        chmod +a 'everyone allow read,write' m1/f1.txt
        chmod 640 m1/f6.txt
        chflags hidden m2/f2.txt
        touch -t 200101010101 m2/f7.txt
        SetFile -d '01/02/2003 04:05:06' m3/f3.txt 2>/dev/null || touch -t 200301020405 m3/f3.txt
        chmod 444 m3/f8.txt
        chmod 4644 m4/f4.txt
        cd ../../repo/src
        xattr -w user.tag source m0/f0.txt
        xattr -w user.other source m4/f9.txt
        chmod +a 'everyone deny write' m2/f2.txt");
    let files = [0, 5, 1, 6, 2, 7, 3, 8, 4, 9].map(|i| format!("src/m{}/f{i}.txt", i % 5));
    let look = |root: &Path| files.clone().map(|f| describe(&root.join(f)));
    let (ours, theirs) = (look(&wt), look(&repo));
    let content = snapshot(&wt);
    let out = sb.cowwt(&repo, &["compact", wt.to_str().unwrap()]);
    let said = text(&ok(&out).stdout);
    assert!(said.contains("新共享 40 个文件"), "{said}");
    for (i, file) in files.iter().enumerate() {
        assert_eq!(look(&wt)[i], ours[i], "{file}");
        assert_eq!(look(&repo)[i], theirs[i], "{file}");
        assert!(sb.cloned(&repo.join(file), &wt.join(file)), "{file}");
    }
    assert!(snapshot(&wt) == content);
    // 否则临时目录无法删除。
    sh("chmod -R -N repo wt");
}

#[cfg(target_os = "macos")]
#[test]
fn untouchable_files_are_skipped() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let file = sb.root.join("wt/src/m1/f1.txt");
    let flag = |f: &str| {
        let mut cmd = std::process::Command::new("chflags");
        ok(&cmd.arg(f).arg(&file).output().unwrap());
    };
    flag("uchg");
    // 禁止删除就是禁止替换。
    let locked = sb.root.join("wt/src/m2/f2.txt");
    let acl = |args: &[&str]| {
        let mut cmd = std::process::Command::new("chmod");
        ok(&cmd.args(args).arg(&locked).output().unwrap());
    };
    acl(&["+a", "everyone deny delete"]);
    let before = (describe(&file), describe(&locked));
    let out = sb.cowwt(&repo, &["compact", "--all"]);
    let said = text(&ok(&out).stdout);
    assert!(said.contains("新共享 38 个文件"), "{said}");
    assert!(said.contains("不支持 2 个"), "{said}");
    assert_eq!((describe(&file), describe(&locked)), before);
    let state = sb.state(&repo);
    assert_eq!(std::fs::read_dir(state.join("journal")).unwrap().count(), 0);
    flag("nouchg");
    acl(&["-N"]);
}

#[cfg(unix)]
#[test]
fn hard_links_stay_linked() {
    use std::os::unix::fs::MetadataExt;
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    settle();
    let file = sb.root.join("wt/src/m1/f1.txt");
    let twin = sb.root.join("twin");
    std::fs::hard_link(&file, &twin).unwrap();
    ok(&sb.cowwt(&repo, &["compact", "--all"]));
    let (a, b) = (file.metadata().unwrap(), twin.metadata().unwrap());
    assert_eq!((a.ino(), a.nlink()), (b.ino(), 2));
    assert_eq!(read(&file), read(&twin));
}

/// 修改时间、权限与内容，所有平台都要保持。
#[test]
fn times_and_permissions_stay_the_same() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../wt"]));
    let file = sb.root.join("wt/src/m1/f1.txt");
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let f = std::fs::OpenOptions::new().write(true).open(&file);
    f.unwrap().set_modified(old).unwrap();
    let look = |p: &Path| {
        let m = p.metadata().unwrap();
        (m.modified().unwrap(), m.created().ok(), m.permissions())
    };
    let before = look(&file);
    ok(&sb.cowwt(&repo, &["compact", "--all"]));
    assert_eq!(look(&file), before);
    assert_eq!(before.0, old);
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
    use std::os::unix::fs::PermissionsExt;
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
    use std::os::unix::fs::PermissionsExt;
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
