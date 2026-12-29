//! 各个来源的提交与目标提交之间的差别，以及目标提交里的锁文件。

use crate::git::cmd::{fits_batch, pipe};
use crate::git::Repo;
use crate::interrupt;
use anyhow::{Context, Result};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub(super) struct Found {
    /// 与目标提交之间不同的文件数；比较不了的（例如对象已被回收）不在其中。
    pub differs: HashMap<String, usize>,
    /// `questions` 里在目标提交中存在的文件与内容编号。
    pub files: HashMap<String, String>,
}

/// 无论有多少个提交与问题，平常最多启动两个 git 进程；都不需要问时一个也不启动。
pub(super) fn look_up(
    repo: &Repo,
    commits: &[&str],
    target: &str,
    questions: &[String],
) -> Result<Found> {
    let mut out = Found::default();
    out.differs.insert(target.to_owned(), 0);
    let mut others: Vec<&str> = commits.iter().copied().filter(|c| *c != target).collect();
    others.sort_unstable();
    others.dedup();
    let questions: Vec<&String> = questions
        .iter()
        .filter(|q| fits_batch(q.as_bytes()))
        .collect();
    if others.is_empty() && questions.is_empty() {
        return Ok(out);
    }
    let mut input = format!("{target}^{{tree}}\n");
    for commit in &others {
        input += &format!("{commit}^{{tree}}\n");
    }
    for path in &questions {
        input += &format!("{target}:{path}\n");
    }
    let mut ask = repo.git_cmd();
    ask.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let found = pipe(&mut ask, input.into_bytes(), &[0])?;
    let found = String::from_utf8_lossy(&found).into_owned();
    // 缺失的对象输出为“名称 missing”，名称里可能有空格。
    let mut found = found.lines().map(|line| line.rsplit_once(' '));
    let mut next = |kind: &str| -> Result<Option<String>> {
        let line = found
            .next()
            .context("unexpected output from git cat-file")?;
        Ok(line
            .filter(|(_, k)| *k == kind)
            .map(|(id, _)| id.to_owned()))
    };
    let goal = next("tree")?;
    let mut pairs = Vec::new();
    for commit in others {
        if let (Some(tree), Some(goal)) = (next("tree")?, &goal) {
            pairs.push((commit, format!("{tree} {goal}\n")));
        }
    }
    for path in questions {
        if let Some(id) = next("blob")? {
            out.files.insert(path.clone(), id);
        }
    }
    if pairs.is_empty() {
        return Ok(out);
    }
    match count_changes(repo, &pairs) {
        Ok(found) => out.differs.extend(found),
        // git 遇到读不了的对象就整批放弃：改为逐个比较，只影响出错的那一个。
        Err(_) => {
            for pair in pairs.chunks(1) {
                interrupt::check()?;
                out.differs
                    .extend(count_changes(repo, pair).unwrap_or_default());
            }
        }
    }
    Ok(out)
}

fn count_changes(repo: &Repo, pairs: &[(&str, String)]) -> Result<HashMap<String, usize>> {
    let mut out = HashMap::new();
    let input: String = pairs.iter().map(|(_, line)| line.as_str()).collect();
    let mut ask = repo.git_cmd();
    ask.args([
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        "--stdin",
    ]);
    let found = pipe(&mut ask, input.into_bytes(), &[0])?;
    // 每一对先原样输出查询行，随后是以 NUL 结尾的路径。
    let mut rest = found.as_slice();
    for (i, (commit, line)) in pairs.iter().enumerate() {
        rest = rest
            .strip_prefix(line.as_bytes())
            .context("unexpected output from git diff-tree")?;
        let next = pairs.get(i + 1).map(|(_, line)| line.as_bytes());
        let mut count = 0;
        while !rest.is_empty() && !next.is_some_and(|n| rest.starts_with(n)) {
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            count += 1;
            rest = rest.get(end + 1..).unwrap_or_default();
        }
        out.insert((*commit).to_owned(), count);
    }
    Ok(out)
}
