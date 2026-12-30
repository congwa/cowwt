//! 调用真实 git 的统一入口。

use crate::interrupt;
use anyhow::{bail, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// 会改变 git 仓库定位的环境变量，进入明确的 worktree 后必须清掉。
const LOCATION_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
];

/// 决定仓库位置的全局选项，进入明确的 worktree 后同样不再适用。
const LOCATION_FLAGS: &[&str] = &["-C", "--git-dir", "--work-tree", "--namespace", "--bare"];

#[derive(Debug, Clone)]
pub struct Git {
    exe: PathBuf,
    /// 用户传入的全部全局选项，用于忠实转发原命令。
    globals: Vec<OsString>,
}

impl Git {
    pub fn discover(globals: &[OsString]) -> Result<Self> {
        let exe = cowwt_git_shim::find_real_git().with_context(|| {
            pick(
                "在 PATH 中找不到真实的 git",
                "cannot find the real git in PATH",
            )
        })?;
        Ok(Self {
            exe,
            globals: globals.to_vec(),
        })
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    fn base(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        // 内部调用不能再次触发 cowwt。
        cmd.env(cowwt_git_shim::BYPASS_ENV, "1");
        cmd
    }

    /// 在用户原本的上下文里执行，带上全部全局选项。
    pub fn as_user(&self) -> Command {
        let mut cmd = self.base();
        cmd.args(&self.globals);
        cmd
    }

    /// 在指定 worktree 里执行：保留 `-c` 之类的配置，去掉仓库定位相关的选项与环境。
    pub fn at(&self, dir: &Path) -> Command {
        let mut cmd = self.base();
        for name in LOCATION_ENV {
            cmd.env_remove(name);
        }
        cmd.args(self.config_globals()).arg("-C").arg(dir);
        cmd
    }

    /// 用独立的索引文件操作一棵没有登记为 worktree 的目录树。
    pub fn detached(&self, git_dir: &Path, tree: &Path, index: &Path) -> Command {
        let mut cmd = self.base();
        for name in LOCATION_ENV {
            cmd.env_remove(name);
        }
        cmd.args(self.config_globals())
            .env("GIT_DIR", as_git_writes(git_dir))
            .env("GIT_WORK_TREE", as_git_writes(tree))
            .env("GIT_INDEX_FILE", as_git_writes(index))
            .current_dir(tree);
        cmd
    }

    fn config_globals(&self) -> Vec<&OsStr> {
        let mut out = Vec::new();
        let mut it = self.globals.iter();
        while let Some(arg) = it.next() {
            let text = arg.to_string_lossy();
            let name = text.split('=').next().unwrap_or_default();
            let takes_value = matches!(
                &*text,
                "-C" | "-c"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--config-env"
                    | "--super-prefix"
                    | "--attr-source"
            );
            let value = if takes_value { it.next() } else { None };
            if !LOCATION_FLAGS.contains(&name) {
                out.push(arg.as_os_str());
                out.extend(value.map(OsString::as_os_str));
            }
        }
        out
    }

    /// 命令行是否临时覆盖了会影响检出内容的配置。
    pub fn overrides_checkout_config(&self) -> bool {
        const KEYS: [&str; 6] = [
            "core.autocrlf",
            "core.eol",
            "core.symlinks",
            "core.attributesfile",
            "core.sparsecheckout",
            "filter.",
        ];
        self.globals.iter().any(|a| {
            let text = a.to_string_lossy().to_ascii_lowercase();
            KEYS.iter()
                .any(|k| text.trim_start_matches("--config-env=").starts_with(k))
        })
    }

    /// `-C` 叠加之后的工作目录，命令行里的相对路径都以它为基准。
    pub fn effective_cwd(&self) -> Result<PathBuf> {
        let mut dir = std::env::current_dir()?;
        let mut it = self.globals.iter();
        while let Some(arg) = it.next() {
            if arg == "-C" {
                if let Some(next) = it.next().filter(|v| !v.is_empty()) {
                    dir.push(next);
                }
            }
        }
        Ok(dir)
    }
}

/// 让 `cmd` 写出完整的普通索引，[`Index::parse`](super::index::Index::parse) 才读得懂。
/// 其余格式与具体的目录或位置绑定，之后由 git 按用户的配置重新建立。
pub fn plain_index(cmd: &mut Command) -> &mut Command {
    for item in [
        "core.splitIndex=false",
        "index.sparse=false",
        "core.untrackedCache=false",
        "core.fsmonitor=false",
    ] {
        cmd.args(["-c", item]);
    }
    cmd
}

/// 部分克隆的仓库缺少对象时不去下载，按缺少处理。本工具自己的查询只为了少做一点事，
/// 不值得让用户等网络，远端也可能根本不响应。
pub fn offline(cmd: &mut Command) -> &mut Command {
    // 前一项要较新的 git 才认识；后一项让旧的 git 也连不出去。
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
}

/// 限时执行，`log` 用来存放错误输出。超时或收到中断时，连同它启动的过滤器一起结束。
pub fn capture_within(cmd: &mut Command, limit: Duration, log: &Path) -> Result<()> {
    // 过滤器可能比 git 活得久并一直占着管道，所以错误输出写进文件。
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(log)?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let is_stopped = interrupt::requested();
        if is_stopped || Instant::now() >= deadline {
            interrupt::kill_group(&mut child);
            let _ = child.wait();
            interrupt::check()?;
            bail!(pick("git 没有及时完成", "git did not finish in time"));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    let said = std::fs::read(log).unwrap_or_default();
    if !status.success() {
        bail!(tr!(
            "git 执行失败（{}）: {}",
            "git failed ({}): {}",
            status,
            String::from_utf8_lossy(&said).trim()
        ));
    }
    Ok(())
}

/// 执行并返回 stdout；非零退出视为错误。
pub fn capture(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = run(cmd)?;
    if !out.status.success() {
        bail!(tr!(
            "git 执行失败（{}）: {}",
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// 同 [`capture`]，返回去掉行尾换行的文本。
pub fn capture_text(cmd: &mut Command) -> Result<String> {
    let bytes = capture(cmd)?;
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches(['\n', '\r'])
        .to_owned())
}

/// 执行并收集输出，不检查退出码。
pub fn run(cmd: &mut Command) -> Result<Output> {
    cmd.stdin(Stdio::null()).output().with_context(|| {
        tr!(
            "无法执行 {}",
            "cannot run {}",
            cmd.get_program().to_string_lossy()
        )
    })
}

/// 只关心是否成功。
pub fn succeeds(cmd: &mut Command) -> bool {
    run(cmd).is_ok_and(|o| o.status.success())
}

/// 向 stdin 写入数据并收集 stdout，允许的退出码由调用方给出。
pub fn pipe(cmd: &mut Command, input: Vec<u8>, ok_codes: &[i32]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().with_context(|| {
        pick(
            "无法打开子进程 stdin",
            "cannot open stdin of the child process",
        )
    })?;
    // 单独的线程写入，避免双方管道同时写满而互相等待。
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.code().is_some_and(|c| ok_codes.contains(&c)) {
        bail!(tr!(
            "git 执行失败（{}）: {}",
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// 用来在 git 的输出里标出边界的随机文字，不会与内容相同。
pub fn random_marker() -> String {
    use std::hash::{BuildHasher, Hasher};
    let random = || std::hash::RandomState::new().build_hasher().finish();
    format!("cowwt-{:016x}{:016x}", random(), random())
}

/// `git cat-file --batch` 的查询能否表达这个路径：查询以换行分隔，开头的空白会被略去，
/// 行尾的回车也会被当作换行的一部分去掉。
pub fn fits_batch(path: &[u8]) -> bool {
    !path.contains(&b'\n')
        && !path.starts_with(b" ")
        && !path.starts_with(b"\t")
        && !path.ends_with(b"\r")
}

/// git 在各个平台上都用 `/` 分隔路径，过滤器与 hook 会原样看到环境变量里的写法。
fn as_git_writes(path: &Path) -> OsString {
    match path.to_str() {
        Some(text) if cfg!(windows) => text.replace('\\', "/").into(),
        _ => path.into(),
    }
}

/// git 的提示一定是英文。拿不准时返回 `false`：没有环境变量时可能采用系统语言。
pub fn speaks_english() -> bool {
    let get = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let Some(locale) = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(get) else {
        return false;
    };
    let english = |tag: &str| tag == "en" || tag.starts_with("en_");
    matches!(&*locale, "C" | "POSIX" | "C.UTF-8")
        || (english(&locale) && get("LANGUAGE").is_none_or(|l| l.split(':').all(english)))
}

/// 子进程退出码；被信号终止时按惯例返回 128 + 信号值。
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}
