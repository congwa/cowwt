//! cowwt 命令行入口。
//!
//! 同一个二进制有三种身份：以 `git` 之名运行时是透明拦截层，
//! 以 `git-cow` 之名运行时是 git 子命令，其余情况是 `cowwt` 本身。

mod cli;
mod cmd;

use std::ffi::OsString;

fn main() {
    let mut argv = std::env::args_os();
    let argv0 = argv.next().unwrap_or_default();
    if cowwt_git_shim::invoked_as_git(&argv0) {
        let args: Vec<OsString> = argv.collect();
        cmd::shim::run(&args);
    }
    std::process::exit(cli::run());
}
