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
    // 以 nosuid 挂载的卷上，批量查询看不到 setuid 位，这样的文件会被跳过。
    let skipped = said.contains("使用中 1 个");
    let shared = 40 - usize::from(skipped);
    assert!(said.contains(&format!("新共享 {shared} 个文件")), "{said}");
    for (i, file) in files.iter().enumerate() {
        assert_eq!(look(&wt)[i], ours[i], "{file}");
        assert_eq!(look(&repo)[i], theirs[i], "{file}");
        if !(skipped && file.ends_with("/f4.txt")) {
            assert!(sb.cloned(&repo.join(file), &wt.join(file)), "{file}");
        }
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
