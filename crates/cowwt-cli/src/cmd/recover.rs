//! 保留区：查看、放回与删除。

use super::worktree::open;
use crate::cli::RecoverAction;
use anyhow::Result;
use cowwt_core::ops::recover::{self, Kept};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::io::{BufRead, Write};

/// 每一组最多逐个列出的文件数。
const LISTED: usize = 20;

pub fn run(action: &RecoverAction) -> Result<i32> {
    let (repo, _) = open()?;
    recover::tidy(&repo);
    match action {
        RecoverAction::List => {
            let kept = recover::list(&repo)?;
            // 没能收尾的操作里可能还有内容，不能说什么都没有。
            let unfinished = recover::abandoned(&repo);
            if unfinished > 0 {
                println!(
                    "{}",
                    tr!(
                        "还有 {unfinished} 个中断的操作没能收尾，其中可能有尚未列出的文件",
                        "{unfinished} interrupted operations could not be finished and may hold files that are not listed"
                    )
                );
            } else if kept.is_empty() {
                println!("{}", pick("没有保留的文件", "No kept files"));
            }
            for k in &kept {
                show(k);
            }
        }
        RecoverAction::Restore { id } => {
            for path in recover::restore(&repo, id)? {
                println!("{}", path.display());
            }
        }
        RecoverAction::Drop { id, yes } => {
            if let Some(kept) = recover::list(&repo)?.iter().find(|k| k.id == *id) {
                show(kept);
                if !yes && !confirmed()? {
                    println!("{}", pick("未删除", "Nothing was deleted"));
                    return Ok(1);
                }
            }
            recover::discard(&repo, id)?;
            println!("{}", pick("已删除", "Deleted"));
        }
    }
    Ok(0)
}

fn show(k: &Kept) {
    match &k.root {
        Some(root) => println!("{}  {}", k.id, root.display()),
        None => println!(
            "{}  {}",
            k.id,
            pick(
                "原位置未知（info.json 无法读取或内容无效）",
                "original location unknown (info.json is unreadable or invalid)"
            )
        ),
    }
    for file in k.files.iter().take(LISTED) {
        println!("    {}", file.display());
    }
    for dir in &k.unreadable {
        let dir = dir.display();
        println!(
            "    {}",
            tr!(
                "无法读取的目录 {dir}/，其中的内容没有列出",
                "unreadable directory {dir}/, its content is not listed"
            )
        );
    }
    if k.files.len() > LISTED {
        let more = k.files.len() - LISTED;
        println!("    {}", tr!("以及另外 {more} 个", "and {more} more"));
    }
}

fn confirmed() -> Result<bool> {
    print!(
        "{} ",
        pick(
            "永久删除以上文件？输入 y 确认:",
            "Delete these files permanently? Type y to confirm:"
        )
    );
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}
