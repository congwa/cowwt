//! 测试沙箱：独立的 HOME、git 配置与 shim，不触碰真实用户环境。
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub const EXE: &str = env!("CARGO_BIN_EXE_cowwt");
const GIT: &str = if cfg!(windows) { "git.exe" } else { "git" };

pub struct Sandbox {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
}

impl Sandbox {
    /// 临时目录默认在系统卷；`COWWT_TEST_DIR` 可指定到 Btrfs、XFS、Dev Drive 等待测卷。
    pub fn new() -> Self {
        Self::within(std::env::var_os("COWWT_TEST_DIR").map(PathBuf::from))
    }

    /// 在 `dir` 里建立；`None` 时用系统的临时目录。
    pub fn within(dir: Option<PathBuf>) -> Self {
        let tmp = match dir {
            Some(dir) => tempfile::tempdir_in(dir).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let root = cowwt_core::fs::canonical(tmp.path());
        let home = root.join("home");
        let shims = home.join(".cowwt").join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join(cowwt_git_shim::SHIM_MARKER), "").unwrap();
        link(Path::new(EXE), &shims.join(GIT));
        std::fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[protocol \"file\"]\n\tallow = always\n",
        )
        .unwrap();
        Self {
            _tmp: tmp,
            root,
            home,
        }
    }

    pub fn shims(&self) -> PathBuf {
        self.home.join(".cowwt").join("shims")
    }

    pub fn path_with_shims(&self) -> std::ffi::OsString {
        let path = std::env::var_os("PATH").unwrap();
        std::env::join_paths(
            [self.shims()]
                .into_iter()
                .chain(std::env::split_paths(&path)),
        )
        .unwrap()
    }

    pub fn env(&self, cmd: &mut Command, dir: &Path) {
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("GIT_") || name.starts_with("COWWT_") {
                cmd.env_remove(&key);
            }
        }
        // 运行测试的机器上可能常驻着以其他用户身份运行的进程，是否忽略它们由外面决定。
        if let Some(trust) = std::env::var_os("COWWT_IGNORE_UNLISTED") {
            cmd.env("COWWT_IGNORE_UNLISTED", trust);
        }
        cmd.current_dir(dir)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("COWWT_HOME", self.home.join(".cowwt"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C")
            .env("COWWT_LANG", "zh")
            // 进度提示是否出现取决于磁盘快慢，测试中统一关闭。
            .env("GIT_PROGRESS_DELAY", "1000")
            .env("PATH", self.path_with_shims())
            .env_remove("ZDOTDIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CLAUDE_CONFIG_DIR");
    }

    /// 经过 shim 的 git，等同于用户在终端里执行。
    pub fn git<S: AsRef<OsStr>>(&self, dir: &Path, args: &[S]) -> Output {
        let mut cmd = Command::new(self.shims().join(GIT));
        self.env(&mut cmd, dir);
        cmd.args(args).output().unwrap()
    }

    /// 完全绕过 cowwt 的原生 git。
    pub fn native<S: AsRef<OsStr>>(&self, dir: &Path, args: &[S]) -> Output {
        let mut cmd = Command::new(cowwt_git_shim::find_real_git().unwrap());
        self.env(&mut cmd, dir);
        cmd.env("COWWT_BYPASS", "1").args(args).output().unwrap()
    }

    pub fn cowwt<S: AsRef<OsStr>>(&self, dir: &Path, args: &[S]) -> Output {
        let mut cmd = Command::new(EXE);
        self.env(&mut cmd, dir);
        cmd.args(args).output().unwrap()
    }

    /// 启动命令但不等它结束。`program` 为 `git` 时经过 shim。
    pub fn start(&self, dir: &Path, program: &str, args: &[&str]) -> std::process::Child {
        let exe = match program {
            "git" => self.shims().join(GIT),
            _ => EXE.into(),
        };
        let mut cmd = Command::new(exe);
        self.env(&mut cmd, dir);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// 启动命令，在名为 `point` 的暂停点停住后返回。`program` 为 `git` 时经过 shim。
    pub fn pause_at(&self, dir: &Path, program: &str, args: &[&str], point: &str) -> Paused {
        let points = tempfile::tempdir_in(&self.root).unwrap();
        std::fs::write(points.path().join(format!("{point}.hold")), "").unwrap();
        let exe = match program {
            "git" => self.shims().join(GIT),
            _ => EXE.into(),
        };
        let mut cmd = Command::new(exe);
        self.env(&mut cmd, dir);
        let child = cmd
            .args(args)
            .env("COWWT_CHECKPOINT_DIR", points.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        Paused {
            child,
            point: point.into(),
            points,
        }
        .wait()
    }

    /// cowwt 在仓库里的状态目录。
    pub fn state(&self, repo: &Path) -> PathBuf {
        repo.join(".git/cowwt")
    }

    /// 新建带初始提交的仓库。
    pub fn repo(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        ok(&self.native(&dir, &["init", "-q"]));
        write(
            &dir.join(".gitignore"),
            "node_modules/\ntarget/\n.venv/\n.env\n.env.local\n.claude/\n",
        );
        write(&dir.join("a.txt"), "alpha\n");
        for i in 0..40 {
            write(
                &dir.join(format!("src/m{}/f{i}.txt", i % 5)),
                &format!("file {i}\n").repeat(2000),
            );
        }
        write(&dir.join("bin/run.sh"), "#!/bin/sh\necho hi\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.join("bin/run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
        }
        self.commit(&dir, "init");
        dir
    }

    pub fn commit(&self, dir: &Path, msg: &str) {
        ok(&self.native(dir, &["add", "-A"]));
        ok(&self.native(dir, &["commit", "-qm", msg]));
        settle();
    }

    pub fn status(&self, dir: &Path) -> String {
        text(&ok(&self.native(dir, &["status", "--porcelain"])).stdout)
    }

    /// 源码是否真的来自克隆，而不是退回了普通检出。
    pub fn cloned(&self, a: &Path, b: &Path) -> bool {
        use cowwt_core::fs::first_extent;
        match (first_extent(a).unwrap(), first_extent(b).unwrap()) {
            (Some(x), Some(y)) => x == y,
            // 平台无法查询物理位置时，用被保留的 mtime 间接判断。
            _ => {
                a.metadata().unwrap().modified().unwrap()
                    == b.metadata().unwrap().modified().unwrap()
            }
        }
    }

    pub fn supports_cow(&self) -> bool {
        let f = self.root.join("cow-sample");
        write(&f, &"x".repeat(65536));
        cowwt_core::fs::can_clone(&f, &self.root)
    }
}

/// 停在暂停点的 cowwt。
pub struct Paused {
    child: std::process::Child,
    point: String,
    points: tempfile::TempDir,
}

impl Paused {
    fn hold(&self) -> PathBuf {
        self.points.path().join(format!("{}.hold", self.point))
    }

    fn wait(mut self) -> Self {
        let reached = self.points.path().join(format!("{}.reached", self.point));
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !reached.exists() {
            if self.child.try_wait().unwrap().is_some() {
                let out = self.child.wait_with_output().unwrap();
                panic!(
                    "没有经过 {}:\n{}{}",
                    self.point,
                    text(&out.stdout),
                    text(&out.stderr)
                );
            }
            assert!(std::time::Instant::now() < limit, "没有到达 {}", self.point);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self
    }

    /// 继续执行，直到停在 `next`。
    pub fn until(mut self, next: &str) -> Self {
        std::fs::write(self.points.path().join(format!("{next}.hold")), "").unwrap();
        std::fs::remove_file(self.hold()).unwrap();
        self.point = next.into();
        self.wait()
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn resume(self) -> Output {
        std::fs::remove_file(self.hold()).unwrap();
        self.child.wait_with_output().unwrap()
    }

    /// 继续执行，不等它结束。
    pub fn release(self) -> std::process::Child {
        std::fs::remove_file(self.hold()).unwrap();
        self.child
    }

    /// 继续执行到结束，并确认途中没有再经过 `point`。
    pub fn resume_avoiding(mut self, point: &str) -> Output {
        let hold = self.points.path().join(format!("{point}.hold"));
        let reached = self.points.path().join(format!("{point}.reached"));
        std::fs::write(&hold, "").unwrap();
        std::fs::remove_file(self.hold()).unwrap();
        let mut passed = false;
        while self.child.try_wait().unwrap().is_none() {
            if reached.exists() {
                // 放行，让它照常结束，再报告。
                passed = true;
                let _ = std::fs::remove_file(&hold);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let out = self.child.wait_with_output().unwrap();
        assert!(!passed, "不应经过 {point}:\n{}", text(&out.stderr));
        out
    }

    /// 强制终止（Unix 上为 `SIGKILL`），没有任何收尾机会。
    pub fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// 等命令自己结束。过了 `limit` 还没结束就终止它并报告，免得整个测试跟着卡住。
pub fn finish_within(mut child: std::process::Child, limit: std::time::Duration) -> Output {
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > limit {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            panic!("一直在等待:\n{}{}", text(&out.stdout), text(&out.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// 改动文件的方式。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Edit {
    /// 写新文件再改名，多数编辑器如此。
    Replace,
    /// 打开原文件写入。
    InPlace,
}

/// 改成同样长度的新内容，并把 mtime 恢复原样：只看大小与 mtime 发现不了。
pub fn sneak(path: &Path, how: Edit) -> String {
    let mtime = path.metadata().unwrap().modified().unwrap();
    let new = "X".repeat(path.metadata().unwrap().len() as usize);
    let target = match how {
        Edit::Replace => path.with_extension("saving"),
        Edit::InPlace => path.to_path_buf(),
    };
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&target)
            .unwrap();
        f.write_all(new.as_bytes()).unwrap();
        f.set_modified(mtime).unwrap();
    }
    if how == Edit::Replace {
        std::fs::rename(&target, path).unwrap();
    }
    new
}

/// 让索引写入时间与文件 mtime 拉开距离，避免落入“同一时刻可能被改动”的保守判断。
pub fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(20));
}

pub fn link(src: &Path, dst: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst).unwrap();
    #[cfg(windows)]
    std::fs::copy(src, dst).map(drop).unwrap();
}

#[track_caller]
pub fn ok(out: &Output) -> &Output {
    assert!(
        out.status.success(),
        "退出码 {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        text(&out.stdout),
        text(&out.stderr)
    );
    out
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// 目录内容快照（不含 `.git`）：路径 → 类型、可执行位与内容。
pub fn snapshot(root: &Path) -> BTreeMap<String, (String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (String, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let path = e.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel == ".git" {
                continue;
            }
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                let t = std::fs::read_link(&path).unwrap();
                out.insert(
                    rel,
                    ("link".into(), t.to_string_lossy().as_bytes().to_vec()),
                );
            } else if ft.is_dir() {
                out.insert(rel, ("dir".into(), vec![]));
                walk(root, &path, out);
            } else {
                #[cfg(unix)]
                let exec =
                    std::os::unix::fs::PermissionsExt::mode(&e.metadata().unwrap().permissions())
                        & 0o100
                        != 0;
                #[cfg(not(unix))]
                let exec = false;
                out.insert(
                    rel,
                    (format!("file x={exec}"), std::fs::read(&path).unwrap()),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
