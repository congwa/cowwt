//! 面向用户的提示。全部写到 stderr，stdout 必须与原生 git 保持一致。

use cowwt_git_shim::tr;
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
