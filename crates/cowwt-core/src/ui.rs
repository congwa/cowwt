//! 面向用户的提示。全部写到 stderr，stdout 必须与原生 git 保持一致。

use cowwt_decide::{Fit, Reason, Rule};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::fmt;
use std::io::IsTerminal;

/// 设为 `1` 时不输出任何提示。
const QUIET_ENV: &str = "COWWT_QUIET";
/// 设为 `1` 时即使 stderr 不是终端也输出摘要和诊断。
const VERBOSE_ENV: &str = "COWWT_VERBOSE";

fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0")
}

pub fn verbose() -> bool {
    flag(VERBOSE_ENV)
}

/// 摘要：仅在交互终端或显式要求时输出，避免干扰解析 stderr 的工具。
pub fn note(msg: &str) {
    if !flag(QUIET_ENV) && (verbose() || std::io::stderr().is_terminal()) {
        eprintln!("cowwt: {msg}");
    }
}

/// 诊断细节：仅在 `COWWT_VERBOSE=1` 时输出。
pub fn detail(msg: &str) {
    if verbose() {
        eprintln!("cowwt: {msg}");
    }
}

/// 需要用户知道的异常情况。
pub fn warn(msg: &str) {
    if !flag(QUIET_ENV) {
        eprintln!("{}", tr!("cowwt: 警告: {msg}", "cowwt: warning: {msg}"));
    }
}

/// 一个来源落选、一项缓存被跳过或没能带入的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// 来源落选。
    Passed(Reason),
    /// 不如当前的热基线，差在这几项缓存上。
    Worse {
        missing: Vec<String>,
        partial: Vec<String>,
        mismatched: Vec<String>,
        older: Vec<String>,
    },
    /// 放不进目标。
    Misfit(Fit),
    /// 只有一部分内容被忽略，又无法预先判断是哪些。
    PartlyIgnored,
    /// 别的程序正在改写它。
    Unsteady,
    /// 构建工具正持有它的锁。
    Building,
    /// 依赖没有装完，或装完之后又被改动过，或无从确认。
    Incomplete,
    /// 不是照着目标的锁文件装的，或无从确认。
    OtherLock,
    /// 其中有按仓库文件修改、生成或复制的内容，与目标不一致，或无从确认。
    OtherInput,
    /// 有内容不早于目标的源码。
    AfterCheckout,
    /// 有内容读不到。
    Gap(String),
    Failed(String),
}

/// 各项名字连成一句。
pub fn list(names: &[String]) -> String {
    names.join(pick("、", ", "))
}

fn passed(reason: &Reason) -> &'static str {
    match reason {
        Reason::Removing => pick(
            "正在被移除，或上一次移除没有完成",
            "it is being removed, or an earlier removal of it did not finish",
        ),
        Reason::Replaced => pick(
            "已被移走、删除或重新创建",
            "it was moved, removed or created again",
        ),
        Reason::Apart => pick("不能写时复制", "it cannot be cloned copy-on-write"),
        Reason::NotNamed => pick("不是指定的来源", "it is not the requested source"),
        Reason::Dirty => pick("有没有提交的改动", "it has uncommitted changes"),
        Reason::Unmerged => pick("分支还没有合并", "its branch is not merged yet"),
        Reason::NoCaches => pick("没有可带入的缓存", "it has no caches to bring along"),
        Reason::Worse(_) => pick(
            "缓存不如热基线",
            "its caches are worse than the warm baseline",
        ),
        Reason::NothingNew => pick(
            "没有比热基线更新的缓存",
            "it has no caches newer than the warm baseline",
        ),
        Reason::Behind(rule) => match rule {
            Rule::Intact => pick("能带入的缓存较少", "it has fewer usable caches"),
            Rule::Changing => pick("缓存较少", "it has fewer caches"),
            Rule::Matching => pick(
                "与锁文件一致的缓存较少",
                "fewer of its caches match the lock files",
            ),
            Rule::Differs => pick("源码差异较多", "more of its source files differ"),
            Rule::Times => pick("缓存较旧", "its caches are older"),
            Rule::Order => pick(
                "其他条件相同，排在后面",
                "it is equally good but listed later",
            ),
        },
        Reason::FewerBrought => pick(
            "实际带入的缓存没有更好",
            "it did not bring along better caches",
        ),
    }
}

fn misfit(fit: Fit) -> &'static str {
    match fit {
        Fit::NotIgnored => pick("在目标中没有被忽略", "it is not ignored in the target"),
        Fit::Occupied => pick(
            "目标中已有同名内容",
            "the target already has something with this name",
        ),
        Fit::Blocked => pick(
            "上级目录在目标中是链接或文件",
            "a parent directory is a link or a file in the target",
        ),
        Fit::Submodule => pick("在目标的子模块里", "it is inside a submodule of the target"),
        Fit::Unreachable => pick(
            "上级目录在目标中不存在",
            "its parent directory does not exist in the target",
        ),
        Fit::Unknown | Fit::Whole | Fit::Partly => pick("可以放入", "it fits"),
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let fixed = match self {
            Self::Passed(reason) => passed(reason),
            Self::Misfit(fit) => misfit(*fit),
            Self::PartlyIgnored => pick("只有一部分内容被忽略", "only part of it is ignored"),
            Self::Unsteady => pick("正在被其他程序修改", "another program is modifying it"),
            Self::Building => pick("正在构建中", "it is being built"),
            Self::Incomplete => pick(
                "没有装完，或装完之后又有改动，或无法确认",
                "it is not fully installed, was modified afterwards, or this cannot be confirmed",
            ),
            Self::OtherLock => pick(
                "不是按目标的锁文件安装的，或无法确认",
                "it was not installed from the lock file of the target, or this cannot be confirmed",
            ),
            Self::OtherInput => pick(
                "其中有取决于仓库文件的内容（补丁、Prisma 客户端或本地目录里的包），与目标不一致，或无法确认",
                "it holds content that depends on files of the repository (patches, a Prisma client or packages copied from a local directory) and does not match the target, or this cannot be confirmed",
            ),
            Self::AfterCheckout => pick(
                "其中有内容不早于工作区的源码",
                "part of it is not older than the source files of the worktree",
            ),
            Self::Gap(e) | Self::Failed(e) => return f.write_str(e),
            Self::Worse {
                missing,
                partial,
                mismatched,
                older,
            } => {
                let mut parts = Vec::new();
                if !missing.is_empty() {
                    parts.push(tr!("缺少 {}", "missing {}", list(missing)));
                }
                if !partial.is_empty() {
                    parts.push(tr!("{} 不完整", "{} is incomplete", list(partial)));
                }
                if !mismatched.is_empty() {
                    parts.push(tr!(
                        "{} 与锁文件不一致",
                        "{} does not match the lock file",
                        list(mismatched)
                    ));
                }
                if !older.is_empty() {
                    parts.push(tr!("{} 较旧", "{} is older", list(older)));
                }
                return f.write_str(&parts.join(pick("；", "; ")));
            }
        };
        f.write_str(fixed)
    }
}

/// 说明 `what` 为什么没有用上。都不影响结果是否正确，只在 `COWWT_VERBOSE=1` 时输出。
pub fn explain(what: &str, cause: &Cause) {
    detail(&tr!(
        "{what} 没有用上: {cause}",
        "{what} was not used: {cause}"
    ));
}

/// 以易读单位显示字节数。
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    const STEP: f64 = 1024.0;
    let mut value = n as f64;
    let mut unit = 0;
    while value >= STEP && unit + 1 < UNITS.len() {
        value /= STEP;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
