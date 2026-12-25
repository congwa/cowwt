//! 配置：内置默认值 < 用户级 `~/.cowwt/config.toml` < 仓库 `.cowwt.toml` < `.cowwt.local.toml`。

use crate::pattern::Pattern;
use crate::ui;
use cowwt_git_shim::tr;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const REPO_FILE: &str = ".cowwt.toml";
pub const LOCAL_FILE: &str = ".cowwt.local.toml";
pub const INCLUDE_FILE: &str = ".worktreeinclude";

const DEFAULT_INCLUDE: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    ".next",
    ".env",
    ".env.local",
];
const DEFAULT_EXCLUDE: &[&str] = &["**/.git", ".claude/worktrees", "**/*.sock", "**/*.pid"];
const DEFAULT_WORKTREE_DIR: &str = "../{repo}.worktrees/{branch}";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// 只有被跟踪的文件，与原生 git 完全等价。
    Strict,
    /// 额外带上命中白名单的忽略缓存。
    Warm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fallback {
    /// 没有写时复制能力时正常检出，并只拷贝小体积配置文件。
    Auto,
    /// 没有写时复制能力时不拷贝任何忽略文件。
    ReflinkOnly,
    /// Linux：用 fuse-overlayfs 共享基线里的缓存目录。
    Overlay,
}

/// 怎样证明克隆的内容正确。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verify {
    /// 每个文件核对一次内容，之后凭文件身份判断有没有变过。
    Stat,
    /// 另外在每次克隆之后重新核对全部内容，能发现通过内存映射进行的改写。
    Content,
}

/// `.env` 这类单个文件取自哪里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalFrom {
    /// 主工作区；裸仓库没有主工作区，取执行命令时所在的工作区。
    Main,
    /// 执行命令时所在的工作区。
    Current,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub enabled: bool,
    pub mode: Mode,
    pub fallback: Fallback,
    pub warm_baseline: bool,
    /// 省略路径时新 worktree 的位置模板，相对主工作区。
    pub worktree_dir: String,
    pub verify: Verify,
    /// 工作线程上限；0 表示自动。
    pub jobs: usize,
    pub local_from: LocalFrom,
    pub include: Vec<Pattern>,
    pub exclude: Vec<Pattern>,
    pub relocate: Relocate,
}

#[derive(Debug, Clone, Copy)]
pub struct Relocate {
    pub python_venv: bool,
    pub cargo_target: bool,
    pub node_modules: bool,
    pub links: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    enabled: Option<bool>,
    mode: Option<Mode>,
    fallback: Option<Fallback>,
    warm_baseline: Option<bool>,
    worktree_dir: Option<String>,
    verify: Option<Verify>,
    jobs: Option<usize>,
    copy_ignored: FileCopyIgnored,
    relocate: FileRelocate,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileCopyIgnored {
    local_from: Option<LocalFrom>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileRelocate {
    python_venv: Option<bool>,
    cargo_target: Option<bool>,
    node_modules: Option<bool>,
    /// 旧名 `windows_junctions` 同样有效；所有平台的绝对链接都由它控制。
    #[serde(alias = "windows_junctions")]
    links: Option<bool>,
}

fn patterns<S: AsRef<str>>(raw: &[S]) -> Vec<Pattern> {
    raw.iter()
        .filter_map(|p| Pattern::parse(p.as_ref()))
        .collect()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: Mode::Warm,
            fallback: Fallback::Auto,
            warm_baseline: true,
            worktree_dir: DEFAULT_WORKTREE_DIR.into(),
            verify: Verify::Stat,
            jobs: 0,
            local_from: LocalFrom::Main,
            include: patterns(DEFAULT_INCLUDE),
            exclude: patterns(DEFAULT_EXCLUDE),
            relocate: Relocate {
                python_venv: true,
                cargo_target: true,
                node_modules: true,
                links: true,
            },
        }
    }
}

impl Config {
    /// 读取某个仓库生效的配置。配置文件有误时给出警告并忽略该文件，不阻断 git 命令。
    pub fn load(repo_root: Option<&Path>) -> Self {
        let mut cfg = Self::default();
        cfg.apply_file(&home().join("config.toml"));
        if let Some(root) = repo_root {
            cfg.apply_file(&root.join(REPO_FILE));
            cfg.apply_file(&root.join(LOCAL_FILE));
            cfg.apply_include_file(&root.join(INCLUDE_FILE));
        }
        // `.git` 永远不能被带进新的 worktree，用户覆盖 exclude 时也要保留。
        cfg.exclude.extend(patterns(&["**/.git"]));
        cfg
    }

    fn apply_file(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        match toml::from_str::<FileConfig>(&text) {
            Ok(file) => self.apply(file),
            Err(e) => ui::warn(&tr!(
                "忽略有误的配置 {}: {e}",
                "ignoring invalid configuration {}: {e}",
                path.display()
            )),
        }
    }

    fn apply(&mut self, f: FileConfig) {
        fn set<T>(slot: &mut T, value: Option<T>) {
            if let Some(v) = value {
                *slot = v;
            }
        }
        set(&mut self.enabled, f.enabled);
        set(&mut self.mode, f.mode);
        set(&mut self.fallback, f.fallback);
        set(&mut self.warm_baseline, f.warm_baseline);
        set(&mut self.worktree_dir, f.worktree_dir);
        set(&mut self.verify, f.verify);
        set(&mut self.jobs, f.jobs);
        set(&mut self.local_from, f.copy_ignored.local_from);
        set(
            &mut self.include,
            f.copy_ignored.include.map(|v| patterns(&v)),
        );
        set(
            &mut self.exclude,
            f.copy_ignored.exclude.map(|v| patterns(&v)),
        );
        set(&mut self.relocate.python_venv, f.relocate.python_venv);
        set(&mut self.relocate.cargo_target, f.relocate.cargo_target);
        set(&mut self.relocate.node_modules, f.relocate.node_modules);
        set(&mut self.relocate.links, f.relocate.links);
    }

    /// `.worktreeinclude`：追加包含规则，`!` 开头的行追加为排除规则。
    fn apply_include_file(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            match line.trim().strip_prefix('!') {
                Some(rest) => self.exclude.extend(Pattern::parse(rest)),
                None => self.include.extend(Pattern::parse(line)),
            }
        }
    }
}

/// cowwt 自己的数据目录：`COWWT_HOME`，否则 `~/.cowwt`（Windows 为 `%LOCALAPPDATA%\cowwt`）。
pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("COWWT_HOME").filter(|p| !p.is_empty()) {
        return p.into();
    }
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(p).join("cowwt");
    }
    user_home().join(".cowwt")
}

pub fn user_home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::Match;

    #[test]
    fn local_file_overrides_repo_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(REPO_FILE),
            "mode = \"strict\"\n[copy_ignored]\ninclude = [\"a\"]\n[relocate]\nwindows_junctions = false\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(LOCAL_FILE), "mode = \"warm\"\n").unwrap();
        std::fs::write(dir.path().join(INCLUDE_FILE), "# c\nb/c\n!secret\n").unwrap();
        let cfg = Config::load(Some(dir.path()));
        assert_eq!(cfg.mode, Mode::Warm);
        assert_eq!(cfg.include.len(), 2);
        assert!(!cfg.relocate.links);
        assert!(cfg
            .exclude
            .iter()
            .any(|p| p.matches("x/secret") == Match::Full));
    }

    /// 文档声称示例文件列出的就是默认值。
    #[test]
    fn example_file_equals_defaults() {
        let text = include_str!("../../../docs/cowwt.example.toml");
        let mut cfg = Config::default();
        cfg.apply(toml::from_str(text).unwrap());
        assert_eq!(format!("{cfg:?}"), format!("{:?}", Config::default()));
    }

    #[test]
    fn broken_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(REPO_FILE), "mode = \"nope\"").unwrap();
        assert_eq!(Config::load(Some(dir.path())).mode, Mode::Warm);
    }
}
