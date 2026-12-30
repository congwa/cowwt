//! 各个来源的提交与目标提交之间的差别，以及目标提交里的锁文件。

use crate::git::cmd::{capture, fits_batch, pipe};
use crate::git::Repo;
use crate::interrupt;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;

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
    let mut absent = Vec::new();
    for path in questions {
        match next("blob")? {
            Some(id) => drop(out.files.insert(path.clone(), id)),
            None => absent.push(path.as_str()),
        }
    }
    // 部分克隆里，内容还没有下载的文件看起来与不存在一样。
    if !absent.is_empty() && is_partial_clone(repo) {
        out.files.extend(listed(repo, target, &absent)?);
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

fn is_partial_clone(repo: &Repo) -> bool {
    let packs = std::fs::read_dir(repo.common_dir.join("objects/pack"));
    let mut packs = packs.into_iter().flatten().flatten();
    packs.any(|e| Path::new(&e.file_name()).extension() == Some(OsStr::new("promisor")))
}

/// `paths` 里在提交 `target` 中存在的文件与内容编号。只读目录对象，不需要文件的内容。
fn listed(repo: &Repo, target: &str, paths: &[&str]) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    // 命令行的长度有限。
    for some in paths.chunks(200) {
        interrupt::check()?;
        let mut ask = repo.git_cmd();
        ask.env("GIT_LITERAL_PATHSPECS", "1");
        let ask = ask.args(["ls-tree", "-z", "--full-tree", target, "--"]);
        let found = capture(ask.args(some))?;
        for line in String::from_utf8_lossy(&found).split('\0') {
            // 权限、类型、编号，制表符之后是路径。
            let Some((about, path)) = line.split_once('\t') else {
                continue;
            };
            let mut about = about.split(' ').skip(1);
            if let (Some("blob"), Some(id)) = (about.next(), about.next()) {
                out.insert(path.to_owned(), id.to_owned());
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
