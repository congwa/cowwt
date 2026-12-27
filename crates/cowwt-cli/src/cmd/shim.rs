//! 透明拦截：除 `worktree add/remove/prune` 外，一律立即交还给真实的 git。

use cowwt_core::git::Git;
use cowwt_core::ops::add::{Outcome, Overrides};
use cowwt_core::ops::{add, remove};
use cowwt_core::ui;
use cowwt_git_shim::tr;
use cowwt_git_shim::{bypassed, classify, exec_real_git, handover_command, Verb};
use std::ffi::OsString;

pub fn run(args: &[OsString]) -> ! {
    let Some(hit) = classify(args).filter(|_| !bypassed()) else {
        exec_real_git(args)
    };
    super::npm::refresh();
    let (Ok(git), Some(mut native)) = (Git::discover(hit.globals), handover_command(args)) else {
        exec_real_git(args)
    };
    let result = match hit.verb {
        // 创建失败时已经回滚干净，可以放心让原生 git 从头执行。
        Verb::Add => add::run(&git, hit.rest, Overrides::default()).or_else(|e| {
            ui::warn(&tr!(
                "加速未成功，改用原生 git: {e:#}",
                "acceleration failed, using plain git instead: {e:#}"
            ));
            Ok(Outcome::PassThrough)
        }),
        Verb::Remove => remove::run(&git, hit.rest, None),
        Verb::Prune => remove::prune(&git, hit.rest),
    };
    let code = result.and_then(|outcome| match outcome {
        Outcome::Done(code) | Outcome::Failed(code) => Ok(code),
        Outcome::PassThrough => add::hand_over(&git, &mut native),
    });
    match code {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("cowwt: {e:#}");
            std::process::exit(1)
        }
    }
}
