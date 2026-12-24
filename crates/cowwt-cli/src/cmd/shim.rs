//! 透明拦截：除 `worktree add/remove/prune` 外，一律立即交还给真实的 git。

use cowwt_core::git::Git;
use cowwt_core::ops::add::Outcome;
use cowwt_core::ops::{add, remove};
use cowwt_core::ui;
use cowwt_git_shim::{bypassed, classify, exec_real_git, Verb};
use std::ffi::OsString;

pub fn run(args: &[OsString]) -> ! {
    let Some(hit) = classify(args).filter(|_| !bypassed()) else {
        exec_real_git(args)
    };
    let result = Git::discover(hit.globals).and_then(|git| match hit.verb {
        Verb::Add => add::run(&git, hit.rest, None),
        Verb::Remove => remove::run(&git, hit.rest, None),
        Verb::Prune => remove::prune(&git, hit.rest),
    });
    match result {
        Ok(Outcome::Done(code)) => std::process::exit(code),
        Ok(Outcome::PassThrough) => exec_real_git(args),
        // 创建失败时已经回滚干净，可以放心让原生 git 从头执行。
        Err(e) if hit.verb == Verb::Add => {
            ui::warn(&format!("加速未成功，改用原生 git: {e:#}"));
            exec_real_git(args)
        }
        Err(e) => {
            eprintln!("cowwt: {e:#}");
            std::process::exit(1)
        }
    }
}
