//! 并发修改下的数据安全：在确定的时刻插入其他程序的动作，检查结果。

mod common;

use common::*;
use std::path::{Path, PathBuf};

fn log(out: &std::process::Output) -> String {
    text(&out.stdout) + &text(&out.stderr)
}

/// 目录里 cowwt 暂存区的残留。
fn leftovers(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".cowwt-")
        })
        .collect()
}

#[track_caller]
fn assert_matches_commit(sb: &Sandbox, wt: &Path) {
    // 重新检出一份作为标准答案，不能依赖 git status：它看不出内容错误。
    let reference = sb.root.join("reference");
    if reference.exists() {
        std::fs::remove_dir_all(&reference).unwrap();
    }
    let head = text(&ok(&sb.native(wt, &["rev-parse", "HEAD"])).stdout);
    std::fs::create_dir(&reference).unwrap();
    let prefix = format!("--prefix={}/", reference.display());
    let index = sb.root.join("reference-index");
    let _ = std::fs::remove_file(&index);
    let mut cmd = std::process::Command::new(cowwt_git_shim::find_real_git().unwrap());
    sb.env(&mut cmd, wt);
    cmd.env("GIT_INDEX_FILE", &index).env("COWWT_BYPASS", "1");
    ok(&cmd.args(["read-tree", head.trim()]).output().unwrap());
    let mut cmd = std::process::Command::new(cowwt_git_shim::find_real_git().unwrap());
    sb.env(&mut cmd, wt);
    cmd.env("GIT_INDEX_FILE", &index).env("COWWT_BYPASS", "1");
    ok(&cmd
        .args(["checkout-index", "-a", &prefix])
        .output()
        .unwrap());
    let (mut got, want) = (snapshot(wt), snapshot(&reference));
    got.retain(|k, _| want.contains_key(k));
    let wrong: Vec<_> = want
        .iter()
        .filter(|(k, v)| got.get(*k) != Some(v))
        .map(|(k, v)| {
            let brief =
                |v: &(String, Vec<u8>)| (v.0.clone(), text(&v.1[..v.1.len().min(20)]), v.1.len());
            (k, got.get(k).map(brief), brief(v))
        })
        .collect();
    assert!(wrong.is_empty(), "工作区内容与提交不一致: {wrong:?}");
}

/// 把文件的修改时间提前。部分 git 只比较到秒，与索引同一秒的文件会被重新读取内容，
/// 那样 git 就替 cowwt 掩盖了错误。
fn age(sb: &Sandbox, repo: &Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
    let files = text(&ok(&sb.native(repo, &["ls-files", "-z"])).stdout);
    for rel in files.split_terminator('\0') {
        let path = repo.join(rel);
        if !path.symlink_metadata().unwrap().is_symlink() {
            let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            f.set_modified(old).unwrap();
        }
    }
    ok(&sb.native(repo, &["update-index", "--refresh"]));
    settle();
}

/// 恢复成提交里的内容。先删除：git 看不出 [`sneak`] 的改动，会跳过它们。
fn restore<S: AsRef<str>>(sb: &Sandbox, repo: &Path, files: &[S]) {
    for rel in files {
        std::fs::remove_file(repo.join(rel.as_ref())).unwrap();
    }
    ok(&sb.native(repo, &["checkout-index", "-a"]));
}

fn aged_repo(sb: &Sandbox) -> PathBuf {
    let repo = sb.repo("repo");
    age(sb, &repo);
    repo
}

#[test]
fn source_edits_never_enter_a_new_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = aged_repo(&sb);
    let mut n = 0;
    for strict in [false, true] {
        for how in [Edit::Replace, Edit::InPlace] {
            for point in ["add.scanned", "add.cloned"] {
                n += 1;
                let wt = sb.root.join(format!("wt{n}"));
                let path = wt.to_str().unwrap().to_owned();
                let mut args = vec!["add", "--detach", &path];
                if strict {
                    args.insert(1, "--strict");
                }
                let run = sb.pause_at(&repo, "cowwt", &args, point);
                // 顶层文件与子目录里的文件走不同的登记方式。
                for rel in ["a.txt", "src/m1/f1.txt"] {
                    sneak(&repo.join(rel), how);
                }
                ok(&run.resume());
                assert_matches_commit(&sb, &wt);
                assert_eq!(sb.status(&wt), "");
                assert!(sb.cloned(&repo.join("src/m2/f2.txt"), &wt.join("src/m2/f2.txt")));
                restore(&sb, &repo, &["a.txt", "src/m1/f1.txt"]);
                age(&sb, &repo);
            }
        }
    }
    assert!(leftovers(&sb.root).is_empty());
}

/// 早先核对过的记录，不能让之后改动过的文件蒙混过关。
#[test]
fn an_index_without_nanoseconds_is_not_trusted() {
    use cowwt_core::fs::{FileId, Stat};
    use cowwt_core::git::index::{HashKind, Index};
    let sb = Sandbox::new();
    let repo = aged_repo(&sb);
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../first"]));
    let target = repo.join("src/m1/f1.txt");
    sneak(&target, Edit::InPlace);
    // 伪造一个只有秒级时间的索引，并让它与改动后的文件完全吻合。
    let file = repo.join(".git/index");
    let mut index = Index::parse(std::fs::read(&file).unwrap(), HashKind::Sha1).unwrap();
    for i in 0..index.entries.len() {
        let path = repo.join(String::from_utf8(index.entries[i].path.clone()).unwrap());
        let mut st = Stat::from(&FileId::read(&path).unwrap());
        st.mtime.1 = 0;
        st.ctime.1 = 0;
        index.adopt(i, &st);
    }
    std::fs::write(&file, index.patched()).unwrap();
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    assert_matches_commit(&sb, &sb.root.join("wt"));
}

#[cfg(unix)]
struct Mapping(*mut u8, usize);

#[cfg(unix)]
impl Mapping {
    /// 可写共享映射，不保留描述符。
    fn new(path: &Path) -> Self {
        use std::os::fd::AsRawFd;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let len = f.metadata().unwrap().len() as usize;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        assert_ne!(at, libc::MAP_FAILED);
        Self(at.cast(), len)
    }

    /// 只写内存，不要求系统落盘，因此时间戳不会更新。
    fn fill(&self, byte: u8) {
        unsafe { std::ptr::write_bytes(self.0, byte, self.1) };
    }
}

#[cfg(unix)]
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.cast(), self.1) };
    }
}

#[cfg(unix)]
#[test]
fn full_verification_catches_memory_mapped_writes() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = aged_repo(&sb);
    let map = Mapping::new(&repo.join("src/m1/f1.txt"));
    let wt = sb.root.join("wt");
    let args = ["add", "--verify", "--detach", wt.to_str().unwrap()];
    let run = sb.pause_at(&repo, "cowwt", &args, "add.scanned");
    map.fill(b'M');
    ok(&run.resume());
    assert_matches_commit(&sb, &wt);
}

#[test]
fn files_created_by_others_during_checkout_survive() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = aged_repo(&sb);
    let wt = sb.root.join("wt");
    let args = ["worktree", "add", "--detach", "../wt"];
    let run = sb.pause_at(&repo, "git", &args, "add.installing");
    write(&wt.join("src/theirs.txt"), "theirs\n");
    write(&wt.join("notes.txt"), "notes\n");
    ok(&run.resume());
    assert_eq!(read(&wt.join("src/theirs.txt")), "theirs\n");
    assert_eq!(read(&wt.join("notes.txt")), "notes\n");
    assert_matches_commit(&sb, &wt);
    assert_eq!(sb.status(&wt), "?? notes.txt\n?? src/theirs.txt\n");

    // 已经装好的目录里出现的新文件同样保留。
    let args = ["worktree", "add", "--detach", "../wt2"];
    let run = sb.pause_at(&repo, "git", &args, "add.installed");
    let wt = sb.root.join("wt2");
    write(&wt.join("src/m1/theirs.txt"), "theirs\n");
    let edited = sneak(&wt.join("src/m2/f2.txt"), Edit::InPlace);
    sneak(&wt.join("a.txt"), Edit::InPlace);
    ok(&run.resume());
    assert_eq!(read(&wt.join("src/m1/theirs.txt")), "theirs\n");
    // 装入之后的改动属于用户，不会再被覆盖。
    assert_eq!(read(&wt.join("src/m2/f2.txt")), edited);
    assert_eq!(
        sb.status(&wt),
        " M a.txt\n M src/m2/f2.txt\n?? src/m1/theirs.txt\n"
    );
}

#[test]
fn caches_created_by_others_are_left_alone() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    for (i, (ours, rel)) in [
        ("node_modules/a/index.js", "node_modules/b/index.js"),
        (".env", ".env"),
    ]
    .into_iter()
    .enumerate()
    {
        // 各用一个仓库，保证停下来的正是要测的那一项。
        let repo = sb.repo(&format!("repo{i}"));
        write(&repo.join(ours), "ours\n");
        let name = format!("../wt{i}");
        let args = ["worktree", "add", "--detach", &name];
        let run = sb.pause_at(&repo, "git", &args, "add.cache-installing");
        let wt = sb.root.join(format!("wt{i}"));
        write(&wt.join(rel), "theirs\n");
        let out = run.resume();
        // 缓存只是锦上添花，没带进去不打扰用户。
        assert!(!log(&out).contains("警告"), "{}", log(&out));
        assert_eq!(read(&wt.join(rel)), "theirs\n");
        assert!(!wt.join("node_modules/a").exists());
        ok(&out);
    }
    assert!(leftovers(&sb.root).is_empty());
}

#[test]
fn a_cache_that_changes_while_cloning() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    for i in 0..50 {
        write(&repo.join(format!("node_modules/p{i}/index.js")), "old\n");
    }
    // 只变化一次：重新克隆，得到的是完整的新状态。
    let args = ["worktree", "add", "--detach", "../once"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-cloned");
    write(&repo.join("node_modules/p1/index.js"), "new\n");
    write(&repo.join("node_modules/p2/index.js"), "new\n");
    ok(&run.resume());
    for i in 1..=2 {
        let file = sb.root.join(format!("once/node_modules/p{i}/index.js"));
        assert_eq!(read(&file), "new\n");
    }

    // 变化只出在工具随时改写的临时目录里（开发服务器开着就是这样）：其余部分前后一致，
    // 去掉这个目录就能用，不必把整个目录再克隆一遍。
    write(&repo.join("node_modules/.cache/loader/kept.json"), "0\n");
    write(&repo.join("node_modules/p9/.cache/t.json"), "0\n");
    let args = ["worktree", "add", "--detach", "../served"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-cloned");
    write(&repo.join("node_modules/.cache/loader/a.json"), "1\n");
    std::fs::remove_file(repo.join("node_modules/.cache/loader/kept.json")).unwrap();
    let out = run.resume_avoiding("add.cache-recloned");
    assert!(!log(ok(&out)).contains("警告"), "{}", log(&out));
    let served = sb.root.join("served");
    for i in 0..50 {
        let file = served.join(format!("node_modules/p{i}/index.js"));
        assert!(file.is_file(), "{}", file.display());
    }
    assert!(!served.join("node_modules/.cache").exists());
    // 没有变化的临时目录照常带入。
    assert_eq!(read(&served.join("node_modules/p9/.cache/t.json")), "0\n");
    assert_eq!(sb.status(&served), "");
    assert!(leftovers(&sb.root).is_empty());
    std::fs::remove_dir_all(repo.join("node_modules/.cache")).unwrap();

    // 别处一直在变化：放弃，不打扰用户。
    let args = ["worktree", "add", "--detach", "../busy"];
    let run = sb.pause_at(&repo, "git", &args, "add.cache-cloned");
    write(&repo.join("node_modules/p3/index.js"), "1\n");
    let run = run.until("add.cache-recloned");
    write(&repo.join("node_modules/p3/index.js"), "2\n");
    let out = run.resume();
    ok(&out);
    assert!(!log(&out).contains("警告"), "{}", log(&out));
    assert!(!sb.root.join("busy/node_modules").exists());
    assert_eq!(sb.status(&sb.root.join("busy")), "");
    assert!(leftovers(&sb.root).is_empty());
}

#[cfg(unix)]
fn registered(sb: &Sandbox, repo: &Path) -> usize {
    text(&ok(&sb.native(repo, &["worktree", "list", "--porcelain"])).stdout)
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

#[cfg(unix)]
fn rev(sb: &Sandbox, repo: &Path, name: &str) -> String {
    let out = sb.native(repo, &["rev-parse", "-q", "--verify", name]);
    text(&out.stdout).trim().to_owned()
}

/// 检出必定失败的仓库；失败之前先执行 `script`。
#[cfg(unix)]
fn failing_repo(sb: &Sandbox, script: &str) -> PathBuf {
    let repo = sb.repo("repo");
    write(&repo.join(".gitattributes"), "bad.bin filter=bad\n");
    write(&repo.join("bad.bin"), "s\n");
    sb.commit(&repo, "bad file");
    let command = format!("{script}; false");
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", &command]));
    ok(&sb.native(&repo, &["config", "filter.bad.required", "true"]));
    repo
}

#[cfg(unix)]
#[test]
fn a_failed_creation_keeps_files_of_others() {
    let sb = Sandbox::new();
    let wt = sb.root.join("wt");
    let script = format!(
        "mkdir -p '{0}/mine' && echo keep > '{0}/mine/data.txt' && echo x >> '{0}/src/m1/f1.txt'",
        wt.display()
    );
    let repo = failing_repo(&sb, &script);
    write(&repo.join("node_modules/a.js"), "a\n");
    let out = sb.git(&repo, &["worktree", "add", "-b", "doomed", "../wt"]);
    assert_eq!(out.status.code(), Some(128), "{}", log(&out));
    assert_eq!(read(&wt.join("mine/data.txt")), "keep\n");
    let said = text(&out.stderr);
    assert!(said.contains("mine/data.txt"), "{said}");
    assert!(!said.contains("f2.txt"), "只列出别人的内容: {said}");
    assert_eq!(registered(&sb, &repo), 2);
    assert!(leftovers(&sb.root).is_empty());

    // 换成没有外部文件的失败，应当完全清理。
    ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", "false"]));
    let out = sb.git(&repo, &["worktree", "add", "-b", "again", "../wt"]);
    assert_eq!(out.status.code(), Some(128));
    assert!(!wt.exists());
    assert_eq!(registered(&sb, &repo), 1);
}

#[cfg(unix)]
#[test]
fn an_interrupted_creation_keeps_files_of_others() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    let wt = sb.root.join("wt");
    for theirs in [false, true] {
        let args = ["worktree", "add", "-b", "doomed", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, "add.installing");
        if theirs {
            write(&wt.join("src/m1/mine.txt"), "keep\n");
        }
        unsafe { libc::kill(run.id() as i32, libc::SIGINT) };
        let out = run.resume();
        assert_eq!(out.status.code(), Some(130), "{}", log(&out));
        assert_eq!(wt.exists(), theirs);
        assert_eq!(registered(&sb, &repo), 1 + usize::from(theirs));
        // 与原生 git 一样，分支始终保留。
        ok(&sb.native(&repo, &["rev-parse", "--verify", "refs/heads/doomed"]));
        if !theirs {
            ok(&sb.native(&repo, &["branch", "-D", "doomed"]));
        } else {
            assert_eq!(read(&wt.join("src/m1/mine.txt")), "keep\n");
            assert!(log(&out).contains("mine.txt"));
        }
        assert!(leftovers(&sb.root).is_empty());
    }

    // 源码已经装入：创建视为完成，不再撤回。
    let args = ["worktree", "add", "-b", "late", "../late"];
    let run = sb.pause_at(&repo, "git", &args, "add.installed");
    unsafe { libc::kill(run.id() as i32, libc::SIGINT) };
    let out = run.resume();
    assert_eq!(out.status.code(), Some(130), "{}", log(&out));
    assert_eq!(sb.status(&sb.root.join("late")), "");
    assert_matches_commit(&sb, &sb.root.join("late"));
}

#[cfg(unix)]
#[test]
fn rolling_back_never_touches_branches() {
    let sb = Sandbox::new();
    // 脚本读取该文件决定要不要改动分支，模拟另一个进程的提交。
    let plan = sb.root.join("plan");
    let script = format!("test ! -s '{0}' || sh '{0}'", plan.display());
    let repo = failing_repo(&sb, &script);
    let head = rev(&sb, &repo, "HEAD");
    let first = rev(&sb, &repo, "HEAD~1");
    let commit = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "theirs"];
    let theirs = text(&ok(&sb.native(&repo, &commit)).stdout)
        .trim()
        .to_owned();
    let run = |args: &[&str]| {
        let mut all = vec!["worktree", "add"];
        all.extend(args);
        let out = sb.git(&repo, &all);
        assert_eq!(out.status.code(), Some(128), "{}", log(&out));
        log(&out)
    };
    ok(&sb.native(&repo, &["branch", "reset-me", &first]));
    ok(&sb.native(&repo, &["branch", "existing", "HEAD"]));

    // 没有别人改动：工作区撤销，分支与原生 git 一样留在登记时的位置。
    write(&plan, "");
    for args in [
        &["-b", "fresh", "../wt"][..],
        &["-B", "reset-me", "../wt", "HEAD"],
        &["../wt", "existing"],
    ] {
        run(args);
        assert!(!sb.root.join("wt").exists());
        assert_eq!(registered(&sb, &repo), 1);
    }
    for branch in ["fresh", "reset-me", "existing"] {
        assert_eq!(rev(&sb, &repo, &format!("refs/heads/{branch}")), head);
    }
    ok(&sb.native(&repo, &["branch", "-D", "fresh"]));

    // 期间分支被更新：保留对方的提交。提交也可能就是在新工作区里做的，因此连它一起保留。
    for (branch, args) in [
        ("fresh", &["-b", "fresh", "../wt"][..]),
        ("reset-me", &["-B", "reset-me", "../wt", "HEAD"]),
        ("existing", &["../wt", "existing"]),
    ] {
        write(
            &plan,
            &format!(
                "unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE; git -C '{}' update-ref refs/heads/{branch} {theirs}",
                repo.display()
            ),
        );
        let said = run(args);
        assert_eq!(
            rev(&sb, &repo, &format!("refs/heads/{branch}")),
            theirs,
            "{said}"
        );
        assert_eq!(registered(&sb, &repo), 2, "{said}");
        ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
    }
}

#[cfg(unix)]
#[test]
fn rolling_back_leaves_unreachable_worktrees_registered() {
    let sb = Sandbox::new();
    let repo = failing_repo(&sb, "true");
    ok(&sb.native(&repo, &["config", "filter.bad.clean", "cat"]));
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", "cat"]));
    ok(&sb.native(&repo, &["worktree", "add", "--detach", "../other"]));
    ok(&sb.native(&repo, &["config", "filter.bad.smudge", "false"]));
    // 所在磁盘暂时没有挂载。
    std::fs::rename(sb.root.join("other"), sb.root.join("offline")).unwrap();
    let out = sb.git(&repo, &["worktree", "add", "--detach", "../wt"]);
    assert_eq!(out.status.code(), Some(128));
    std::fs::rename(sb.root.join("offline"), sb.root.join("other")).unwrap();
    assert_eq!(registered(&sb, &repo), 2);
    assert_eq!(sb.status(&sb.root.join("other")), "");
}

#[test]
fn changed_checkout_rules_take_effect() {
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    write(
        &repo.join(".gitattributes"),
        "*.auto text=auto\n*.up filter=up\n*.id ident\n",
    );
    write(&repo.join("t.auto"), "one\ntwo\n");
    write(&repo.join("t.up"), "lower\n");
    write(&repo.join("t.id"), "$Id$\n");
    sb.commit(&repo, "attributes");
    let upper: (&str, &str) = ("filter.up.smudge", "tr a-z A-Z");
    let steps: [&[(&str, &str)]; 6] = [
        &[],
        &[("core.autocrlf", "true")],
        &[("core.autocrlf", "false"), ("core.eol", "crlf")],
        &[("core.eol", "lf"), upper],
        &[("filter.up.smudge", "")],
        &[],
    ];
    for (i, step) in steps.iter().enumerate() {
        for (key, value) in *step {
            if value.is_empty() {
                ok(&sb.native(&repo, &["config", "--unset", key]));
            } else {
                ok(&sb.native(&repo, &["config", key, value]));
            }
        }
        let (native, fast) = (format!("../n{i}"), format!("../f{i}"));
        ok(&sb.native(&repo, &["worktree", "add", "--detach", &native]));
        ok(&sb.git(&repo, &["worktree", "add", "--detach", &fast]));
        let (a, b) = (sb.root.join(&native[3..]), sb.root.join(&fast[3..]));
        let (mut a, mut b) = (snapshot(&a), snapshot(&b));
        a.retain(|_, (kind, _)| kind != "dir");
        b.retain(|_, (kind, _)| kind != "dir");
        assert!(a == b, "第 {i} 步与原生检出不一致");
    }
}

/// 用脚本代替 git-lfs：每次下载都记一笔，用来确认核对过程不会触发下载。
#[cfg(unix)]
#[test]
fn lfs_files_are_verified_without_downloading() {
    use std::os::unix::fs::PermissionsExt;
    const CONTENT: &str = "large file content\n";
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let (log, store) = (sb.root.join("lfs.log"), sb.root.join("store"));
    let fake = sb.shims().join("git-lfs");
    write(
        &fake,
        &format!(
            r#"#!/bin/sh
case "$1" in
clean)
  t=$(mktemp); cat > "$t"
  if head -c 40 "$t" | grep -q '^version https://git-lfs'; then cat "$t"; exit; fi
  h=$(shasum -a 256 "$t" 2>/dev/null || sha256sum "$t"); h=${{h%% *}}
  mkdir -p '{store}'; cp "$t" '{store}'/"$h"
  printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%s\nsize %s\n' "$h" "$(($(wc -c < "$t")))"
  ;;
smudge)
  echo smudge >> '{log}'
  p=$(cat); h=$(printf '%s\n' "$p" | sed -n 's/^oid sha256://p')
  cat '{store}'/"$h"
  ;;
esac
"#,
            store = store.display(),
            log = log.display()
        ),
    );
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let repo = sb.repo("repo");
    for (k, v) in [
        ("filter.lfs.clean", "git-lfs clean -- %f"),
        ("filter.lfs.smudge", "git-lfs smudge -- %f"),
        ("filter.lfs.required", "true"),
    ] {
        ok(&sb.native(&repo, &["config", k, v]));
    }
    write(&repo.join(".gitattributes"), "*.big filter=lfs -text\n");
    write(&repo.join("data/x.big"), CONTENT);
    sb.commit(&repo, "lfs");
    assert!(
        text(&ok(&sb.native(&repo, &["show", "HEAD:data/x.big"])).stdout).contains("oid sha256")
    );

    let _ = std::fs::remove_file(&log);
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    let copy = sb.root.join("wt/data/x.big");
    assert_eq!(read(&copy), CONTENT);
    assert!(!log.exists(), "已经下载过的文件不应再次下载");
    assert_eq!(sb.status(&sb.root.join("wt")), "");

    // 源里只有指针：不能把指针当作内容克隆过去。
    let pointer = text(&ok(&sb.native(&repo, &["show", "HEAD:data/x.big"])).stdout);
    write(&repo.join("data/x.big"), &pointer);
    ok(&sb.native(&repo, &["add", "data/x.big"]));
    settle();
    ok(&sb.native(&repo, &["worktree", "remove", "--force", "../wt"]));
    ok(&sb.git(&repo, &["worktree", "add", "--detach", "../wt"]));
    assert_eq!(read(&copy), CONTENT);
    assert!(log.exists());
}

#[test]
fn local_config_comes_from_the_main_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = sb.repo("repo");
    write(&repo.join(".env"), "FROM=main\n");
    ok(&sb.git(&repo, &["worktree", "add", "-b", "rich", "../rich"]));
    let rich = sb.root.join("rich");
    write(&rich.join(".env"), "FROM=rich\n");
    write(&rich.join(".env.local"), "ONLY=rich\n");
    write(&rich.join("node_modules/a.js"), "a\n");
    let wt = sb.root.join("wt");
    ok(&sb.git(&rich, &["worktree", "add", "--detach", "../wt"]));
    assert_eq!(read(&wt.join(".env")), "FROM=main\n");
    assert_eq!(read(&wt.join("node_modules/a.js")), "a\n");
    assert!(!wt.join(".env.local").exists(), "主工作区没有的不带入");

    write(
        &sb.home.join(".cowwt/config.toml"),
        "[copy_ignored]\nlocal_from = \"current\"\n",
    );
    ok(&sb.git(&rich, &["worktree", "add", "--detach", "../wt2"]));
    assert_eq!(read(&sb.root.join("wt2/.env")), "FROM=rich\n");
}

// ---------- compact ----------

/// 与主工作区内容相同、但没有共享的工作区。
fn separate(sb: &Sandbox) -> (PathBuf, PathBuf) {
    let repo = sb.repo("repo");
    ok(&sb.native(&repo, &["worktree", "add", "-b", "w", "../wt"]));
    settle();
    (repo, sb.root.join("wt"))
}

const VICTIM: &str = "src/m1/f1.txt";

fn supports_compact(sb: &Sandbox) -> bool {
    sb.supports_cow()
}

#[test]
fn compact_ignores_changes_in_the_reference() {
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let before = snapshot(&wt);
    for how in [Edit::Replace, Edit::InPlace] {
        let args = ["compact", "--fast", wt.to_str().unwrap()];
        let run = sb.pause_at(&repo, "cowwt", &args, "compact.compared");
        for i in 0..40 {
            sneak(&repo.join(format!("src/m{}/f{i}.txt", i % 5)), how);
        }
        ok(&run.resume());
        assert!(snapshot(&wt) == before, "{how:?}");
        assert_eq!(sb.status(&wt), "");
        let all: Vec<String> = (0..40)
            .map(|i| format!("src/m{}/f{i}.txt", i % 5))
            .collect();
        restore(&sb, &repo, &all);
        settle();
        // 重新拆开，供下一轮使用。
        for i in 0..40 {
            let path = wt.join(format!("src/m{}/f{i}.txt", i % 5));
            let data = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, data).unwrap();
        }
    }
}

/// 用户在任何时刻的最后一次操作，都必须在原路径上可见，或者在保留区里。
#[cfg(target_os = "macos")]
#[test]
fn compact_never_loses_the_last_edit() {
    use std::os::unix::fs::PermissionsExt;
    #[derive(Debug, Clone, Copy)]
    enum Act {
        Edit(Edit),
        Delete,
        Chmod,
    }
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let path = wt.join(VICTIM);
    let original = read(&path);
    for point in [
        "compact.compared",
        "compact.swapped",
        "compact.judging",
        "compact.settled",
    ] {
        for act in [
            Act::Edit(Edit::Replace),
            Act::Edit(Edit::InPlace),
            Act::Delete,
            Act::Chmod,
        ] {
            let _ = std::fs::remove_file(&path);
            write(&path, &original);
            let args = ["compact", "--fast", wt.to_str().unwrap()];
            let run = sb.pause_at(&repo, "cowwt", &args, point);
            let edited = match act {
                Act::Edit(how) => Some(sneak(&path, how)),
                Act::Delete => {
                    std::fs::remove_file(&path).unwrap();
                    None
                }
                Act::Chmod => {
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                    Some(original.clone())
                }
            };
            let out = run.resume();
            let said = format!("{point} {act:?}\n{}", log(&out));
            assert_eq!(out.status.code(), Some(0), "{said}");
            match edited {
                Some(text) => assert!(read(&path) == text, "{said}"),
                None => assert!(!path.exists(), "{said}"),
            }
            if matches!(act, Act::Chmod) {
                let mode = path.metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{said}");
            }
            assert!(!sb.state(&repo).join("recovered").exists(), "{said}");
            assert!(empty(&sb.state(&repo).join("txn")), "{said}");
            assert!(empty(&sb.state(&repo).join("journal")), "{said}");
        }
    }
}

/// 换上去的文件随即被改写并恢复 mtime：索引不能把它登记成没有改动。
#[cfg(target_os = "macos")]
#[test]
fn compact_never_hides_an_edit_from_git() {
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    age(&sb, &wt);
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    for (point, how, file) in [
        ("compact.swapped", Edit::InPlace, "src/m1/f1.txt"),
        ("compact.judging", Edit::InPlace, "src/m2/f2.txt"),
        ("compact.settled", Edit::InPlace, "src/m3/f3.txt"),
        ("compact.swapped", Edit::Replace, "src/m4/f4.txt"),
    ] {
        // 先拆开，保证它会被处理。
        let path = wt.join(file);
        let data = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, data).unwrap();
        age(&sb, &wt);
        let run = sb.pause_at(&repo, "cowwt", &args, point);
        let edited = sneak(&path, how);
        ok(&run.resume());
        assert!(read(&path) == edited, "{point}");
        assert_eq!(sb.status(&wt), format!(" M {file}\n"), "{point} {how:?}");
        let diff = ok(&sb.native(&wt, &["diff", "--name-only"])).clone();
        assert_eq!(text(&diff.stdout), format!("{file}\n"));
        restore(&sb, &wt, &[file]);
    }
}

#[cfg(target_os = "macos")]
fn empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_none())
}

/// 交换期间旧文件仍被写入，路径上又出现了新版本：两个都要留下。
#[cfg(target_os = "macos")]
#[test]
fn compact_keeps_both_sides_of_a_conflict() {
    use std::io::Write;
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let path = wt.join(VICTIM);
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    // 交换之前已经打开的文件不会被换走，因此在检查之后才打开。
    let run = sb.pause_at(&repo, "cowwt", &args, "compact.checked");
    let mut old = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let run = run.until("compact.swapped");
    old.write_all(b"written to the old file\n").unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "a new version").unwrap();
    let out = run.resume();
    assert_eq!(out.status.code(), Some(3), "{}", log(&out));
    assert!(text(&out.stdout).contains("冲突 1 个"), "{}", log(&out));
    assert_eq!(read(&path), "a new version");
    // 留在原处的不一定是较新的那个，提示不能这样说。
    assert!(!log(&out).contains("较新"), "{}", log(&out));

    let listed = text(&ok(&sb.cowwt(&repo, &["recover", "list"])).stdout);
    assert!(listed.contains(VICTIM), "{listed}");
    let id = listed.split_whitespace().next().unwrap().to_owned();
    // 没有确认就不删除。
    assert_eq!(
        sb.cowwt(&repo, &["recover", "drop", &id]).status.code(),
        Some(1)
    );
    let restored = text(&ok(&sb.cowwt(&repo, &["recover", "restore", &id])).stdout);
    let restored = PathBuf::from(restored.trim());
    assert_ne!(restored, path);
    assert!(read(&restored).ends_with("written to the old file\n"));
    assert_eq!(read(&path), "a new version");
    let listed = text(&ok(&sb.cowwt(&repo, &["recover", "list"])).stdout);
    assert!(listed.contains("没有保留的文件"), "{listed}");
}

#[cfg(unix)]
#[test]
fn compact_respects_files_in_use() {
    use std::io::Write;
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let (held, mapped) = (wt.join(VICTIM), wt.join("src/m2/f2.txt"));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&held)
        .unwrap();
    let map = Mapping::new(&mapped);
    let out = sb.cowwt(&repo, &["compact", wt.to_str().unwrap()]);
    let said = text(&ok(&out).stdout);
    if cfg!(target_os = "macos") {
        assert!(said.contains("新共享 38 个文件"), "{said}");
        assert!(said.contains("使用中 2 个"), "{said}");
    }
    file.write_all(b"after compact\n").unwrap();
    file.sync_all().unwrap();
    map.fill(b'M');
    assert!(read(&held).ends_with("after compact\n"));
    assert!(read(&mapped).bytes().all(|b| b == b'M'));
    assert_eq!(sb.status(&wt), " M src/m1/f1.txt\n M src/m2/f2.txt\n");
    assert_eq!(sb.status(&repo), "");
}

#[cfg(unix)]
#[test]
fn one_bad_file_does_not_stop_compact() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    if !supports_compact(&sb) || unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (repo, wt) = separate(&sb);
    let bad = wt.join(VICTIM);
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
    let out = sb.cowwt(&repo, &["compact", wt.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{}", log(&out));
    assert!(
        text(&out.stdout).contains("新共享 39 个文件"),
        "{}",
        log(&out)
    );
    assert!(text(&out.stderr).contains("f1.txt"));
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(sb.status(&wt), "");
}

#[test]
fn compact_keeps_the_index_up_to_date() {
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    ok(&sb.native(&wt, &["update-index", "--force-untracked-cache"]));
    ok(&sb.native(&wt, &["status"]));
    settle();
    let index = repo.join(".git/worktrees/wt/index");
    let has_extension = || {
        let data = std::fs::read(&index).unwrap();
        data.windows(4).any(|w| w == b"UNTR")
    };
    assert!(has_extension());
    let dry = text(&ok(&sb.cowwt(&repo, &["compact", "--dry-run", "--all"])).stdout);
    assert!(dry.contains("将比较 40 个文件"), "{dry}");
    let out = sb.cowwt(&repo, &["compact", "--all"]);
    assert!(text(&ok(&out).stdout).contains("新共享 40 个文件"));
    assert!(has_extension());
    // diff-files 只比较 stat，不会重新读取内容；有输出说明索引没有跟上。
    assert_eq!(text(&ok(&sb.native(&wt, &["diff-files"])).stdout), "");
    ok(&sb.native(&wt, &["fsck"]));

    // 共享之后各改各的。
    write(&wt.join(VICTIM), "changed\n");
    assert_ne!(read(&repo.join(VICTIM)), "changed\n");
    write(&repo.join("src/m3/f3.txt"), "main\n");
    assert_ne!(read(&wt.join("src/m3/f3.txt")), "main\n");
}

/// 只读检查能找出旧版本可能留下的问题。
#[test]
fn doctor_finds_silently_wrong_files() {
    use cowwt_core::fs::{FileId, Stat};
    use cowwt_core::git::index::{HashKind, Index};
    let sb = Sandbox::new();
    let repo = sb.repo("repo");
    ok(&sb.cowwt(&repo, &["doctor", "--verify-content"]));
    // 部分 git 只比较到秒，修改时间要早于索引一秒以上才不会重新读取内容。
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
    let victim = std::fs::OpenOptions::new()
        .write(true)
        .open(repo.join(VICTIM));
    victim.unwrap().set_modified(old).unwrap();
    sneak(&repo.join(VICTIM), Edit::InPlace);
    settle();
    let file = repo.join(".git/index");
    let mut index = Index::parse(std::fs::read(&file).unwrap(), HashKind::Sha1).unwrap();
    let at = index
        .entries
        .iter()
        .position(|e| e.path == VICTIM.as_bytes())
        .unwrap();
    index.adopt(at, &Stat::from(&FileId::read(&repo.join(VICTIM)).unwrap()));
    std::fs::write(&file, index.patched()).unwrap();
    assert_eq!(sb.status(&repo), "", "git 看不出来");
    let out = sb.cowwt(&repo, &["doctor", "--verify-content"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("f1.txt"), "{}", log(&out));
}

/// 前台创建期间，去重必须停下来等待。
#[test]
fn compact_yields_to_a_running_creation() {
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let args = ["worktree", "add", "--detach", "../other"];
    let creating = sb.pause_at(&repo, "git", &args, "add.scanned");
    let mut cmd = std::process::Command::new(EXE);
    sb.env(&mut cmd, &repo);
    let mut compact = cmd
        .args(["compact", "--fast", wt.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    assert!(compact.try_wait().unwrap().is_none(), "应当在等待");
    assert!(!sb.cloned(&repo.join(VICTIM), &wt.join(VICTIM)));
    ok(&creating.resume());
    let out = compact.wait_with_output().unwrap();
    assert!(text(&ok(&out).stdout).contains("新共享 40 个文件"));
}

/// 用户让 git 不比较 ctime 时，索引看不出恢复了 mtime 的改动，由 cowwt 自己核对。
#[test]
fn edits_before_the_index_is_written_show_up_without_ctime() {
    for point in ["add.installed", "add.indexing"] {
        let sb = Sandbox::new();
        let repo = sb.repo("repo");
        ok(&sb.native(&repo, &["config", "core.trustctime", "false"]));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for rel in ["a.txt", "src/m1/f1.txt"] {
            let file = std::fs::File::options()
                .write(true)
                .open(repo.join(rel))
                .unwrap();
            file.set_modified(old).unwrap();
        }
        ok(&sb.native(&repo, &["update-index", "--refresh"]));
        let args = ["worktree", "add", "--detach", "../wt"];
        let run = sb.pause_at(&repo, "git", &args, point);
        let wt = sb.root.join("wt");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        sneak(&wt.join("src/m1/f1.txt"), Edit::InPlace);
        ok(&run.resume());
        assert_eq!(sb.status(&wt), " M src/m1/f1.txt\n", "{point}");
    }
}

/// 只读打开的文件同样不能换掉：换掉之后它读不到别人写入的内容，加在上面的锁也失效。
#[cfg(target_os = "macos")]
#[test]
fn compact_leaves_files_that_are_only_read() {
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let (locked, watched) = (wt.join(VICTIM), wt.join("src/m2/f2.txt"));
    let mut reader = std::fs::File::open(&locked).unwrap();
    assert_eq!(unsafe { libc::flock(reader.as_raw_fd(), libc::LOCK_EX) }, 0);
    // 只为接收变更通知而打开的不算，否则文件监听会让整个工作区都无法去重。
    let watching = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY)
        .open(&watched)
        .unwrap();
    let said = text(&ok(&sb.cowwt(&repo, &["compact", "--fast", wt.to_str().unwrap()])).stdout);
    assert!(said.contains("新共享 39 个文件"), "{said}");
    assert!(said.contains("使用中 1 个"), "{said}");
    drop(watching);

    let mut other = std::fs::OpenOptions::new()
        .append(true)
        .open(&locked)
        .unwrap();
    let busy = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(busy, -1, "锁仍然挡得住按路径打开的程序");
    other.write_all(b"appended later\n").unwrap();
    let mut seen = String::new();
    reader.rewind().unwrap();
    reader.read_to_string(&mut seen).unwrap();
    assert!(seen.ends_with("appended later\n"));
}

/// 已经被打开的文件一刻也不离开原来的路径。
#[cfg(target_os = "macos")]
#[test]
fn compact_never_moves_a_file_that_is_already_open() {
    use std::os::unix::fs::MetadataExt;
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let path = wt.join(VICTIM);
    let held = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let ino = held.metadata().unwrap().ino();
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    let run = sb.pause_at(&repo, "cowwt", &args, "compact.swapped");
    assert_eq!(path.metadata().unwrap().ino(), ino);
    let out = run.resume();
    assert!(
        text(&ok(&out).stdout).contains("使用中 1 个"),
        "{}",
        log(&out)
    );
    assert_eq!(path.metadata().unwrap().ino(), ino);
}

/// 在不许查询其他进程的沙箱里，查不到不能当成没人在用。
#[cfg(target_os = "macos")]
#[test]
fn compact_does_not_guess_inside_a_sandbox() {
    use std::io::Write;
    const SANDBOX: &str = "/usr/bin/sandbox-exec";
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let path = wt.join(VICTIM);
    let compact = |profile: &str, trust: bool| {
        let mut cmd = std::process::Command::new(SANDBOX);
        sb.env(&mut cmd, &repo);
        cmd.env_remove("COWWT_IGNORE_UNLISTED");
        if trust {
            cmd.env("COWWT_IGNORE_UNLISTED", "1");
        }
        cmd.args(["-p", profile, EXE, "compact", "--fast"])
            .arg(&wt)
            .output()
            .unwrap()
    };
    let others = "(version 1) (allow default) (deny process-info* (target others))";
    let listing = "(version 1) (allow default) (deny process-info-listpids)";
    // 已经身处更严格的沙箱时无法再套一层，这项测试无从进行。
    let usable = std::process::Command::new(SANDBOX)
        .args(["-p", others, "/usr/bin/true"])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        return;
    }
    let mut held = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    for profile in [others, listing] {
        let out = compact(profile, false);
        assert_eq!(out.status.code(), Some(0), "{}", log(&out));
        assert!(
            text(&out.stdout).contains("新共享 0 个文件"),
            "{}",
            log(&out)
        );
        assert!(text(&out.stdout).contains("使用中 40 个"), "{}", log(&out));
        // 不打扰用户：换到不受限制的环境里，下一次运行自然会处理。
        assert_eq!(text(&out.stderr), "", "{}", log(&out));
    }
    held.write_all(b"saved by the holder\n").unwrap();
    assert!(read(&path).ends_with("saved by the holder\n"));
    drop(held);
    restore(&sb, &wt, &[VICTIM]);
    settle();
    // 用户担保没有别的程序在用时照常进行。
    let out = compact(others, true);
    assert!(
        text(&ok(&out).stdout).contains("新共享 40 个文件"),
        "{}",
        log(&out)
    );
    assert_eq!(sb.status(&wt), "");
}

/// 经映射改写、还没有解除映射的源文件，时间戳不变，以前的核对结果不能再用。
#[cfg(target_os = "macos")]
#[test]
fn mapped_writes_never_enter_a_new_worktree() {
    let sb = Sandbox::new();
    if !sb.supports_cow() {
        return;
    }
    let repo = aged_repo(&sb);
    // 先建一次，留下核对记录。
    ok(&sb.cowwt(&repo, &["add", "--detach", "../first"]));
    let victim = repo.join("src/m1/f1.txt");
    let before = cowwt_core::fs::FileId::read(&victim).unwrap();
    let map = Mapping::new(&victim);
    map.fill(b'M');
    assert_eq!(cowwt_core::fs::FileId::read(&victim).unwrap(), before);
    let wt = sb.root.join("wt");
    ok(&sb.cowwt(&repo, &["add", "--detach", wt.to_str().unwrap()]));
    assert_matches_commit(&sb, &wt);
    assert_eq!(sb.status(&wt), "");
    // 其余文件仍然来自克隆。
    assert!(sb.cloned(&repo.join("src/m2/f2.txt"), &wt.join("src/m2/f2.txt")));

    // 克隆之后才写入的同样不能混进去。
    let later = sb.root.join("later");
    let args = ["add", "--detach", later.to_str().unwrap()];
    let other = Mapping::new(&repo.join("src/m3/f3.txt"));
    let run = sb.pause_at(&repo, "cowwt", &args, "add.scanned");
    other.fill(b'N');
    ok(&run.resume());
    assert_matches_commit(&sb, &later);
    drop((map, other));
}

/// 缓存里读不了的目录只跳过它自己，其余照常处理，并指出是哪一个。
#[cfg(unix)]
#[test]
fn an_unreadable_cache_directory_does_not_stop_compact() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    if !supports_compact(&sb) || unsafe { libc::geteuid() } == 0 {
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
    if !supports_compact(&sb) {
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
    assert!(empty(&sb.state(&repo).join("txn")));
    drop(volume);
}

/// 换下来的替换品只是被人只读打开着：没有人能改它，内容也与路径上的文件相同，
/// 这不是两个版本。
#[cfg(target_os = "macos")]
#[test]
fn a_reader_of_the_replacement_is_not_a_conflict() {
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let path = wt.join(VICTIM);
    let before = read(&path);
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    let run = sb.pause_at(&repo, "cowwt", &args, "compact.checked");
    // 在检查之后打开，交换照常进行；之后发现它被打开着，于是换回。
    let old = std::fs::File::open(&path).unwrap();
    let run = run.until("compact.swapped");
    // 此刻路径上是替换品。git、clangd 这类程序读文件时用的是只读的私有映射，
    // 它的保护位里带着写入，却改不了文件。
    let replacement = std::fs::File::open(&path).unwrap();
    let view = {
        use std::os::fd::AsRawFd;
        let fd = replacement.as_raw_fd();
        // SAFETY: 长度不超过文件大小，测试结束前解除。
        unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        }
    };
    assert_ne!(view, libc::MAP_FAILED);
    let out = run.resume();
    // SAFETY: 与上面的映射配对。
    unsafe { libc::munmap(view, 4096) };
    assert_eq!(out.status.code(), Some(0), "{}", log(&out));
    assert!(!log(&out).contains("冲突"), "{}", log(&out));
    assert!(text(&out.stdout).contains("使用中 1 个"), "{}", log(&out));
    assert_eq!(read(&path), before);
    let mut seen = String::new();
    for mut file in [old, replacement] {
        seen.clear();
        std::io::Read::read_to_string(&mut file, &mut seen).unwrap();
        assert_eq!(seen, before);
    }
    assert!(!sb.state(&repo).join("recovered").exists());
    assert_eq!(sb.status(&wt), "");
}

/// 在不许查询其他进程的沙箱里收尾，只能把整批相同的副本都留下；不如留给能查询的环境。
#[cfg(target_os = "macos")]
#[test]
fn an_interrupted_compact_is_not_settled_inside_a_sandbox() {
    const SANDBOX: &str = "/usr/bin/sandbox-exec";
    let sb = Sandbox::new();
    if !supports_compact(&sb) {
        return;
    }
    let (repo, wt) = separate(&sb);
    let others = "(version 1) (allow default) (deny process-info* (target others))";
    let usable = std::process::Command::new(SANDBOX)
        .args(["-p", others, "/usr/bin/true"])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        return;
    }
    let before = snapshot(&wt);
    let args = ["compact", "--fast", wt.to_str().unwrap()];
    sb.pause_at(&repo, "cowwt", &args, "compact.swapped").kill();
    let mut cmd = std::process::Command::new(SANDBOX);
    sb.env(&mut cmd, &repo);
    cmd.env_remove("COWWT_IGNORE_UNLISTED");
    let out = cmd.args(["-p", others, EXE, "doctor"]).output().unwrap();
    assert!(log(&out).contains("不允许查询其他进程"), "{}", log(&out));
    assert!(!log(&out).contains("其他用户"), "{}", log(&out));
    assert!(!sb.state(&repo).join("recovered").exists());
    assert_eq!(snapshot(&wt), before);
    // 回到不受限制的环境，照常收尾，什么都不需要保留。
    let out = sb.cowwt(&repo, &["doctor"]);
    assert!(!log(&out).contains("未能收尾"), "{}", log(&out));
    assert!(!sb.state(&repo).join("recovered").exists());
    assert!(empty(&sb.state(&repo).join("txn")));
    assert_eq!(snapshot(&wt), before);
    assert_eq!(sb.status(&wt), "");
}

/// 已跟踪的目录读不了时同样只跳过它自己，并指出是哪一个；在参考工作区里也不例外。
#[cfg(unix)]
#[test]
fn an_unreadable_tracked_directory_does_not_stop_compact() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    if !supports_compact(&sb) || unsafe { libc::geteuid() } == 0 {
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
    use std::os::unix::fs::PermissionsExt;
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
