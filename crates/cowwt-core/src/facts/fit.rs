//! 一项缓存能不能放进目标。只由这里回答。

use super::cache::slashed;
use crate::config::Config;
use crate::fs::{parents, Parents};
use crate::git::cmd::pipe;
use crate::git::index::Index;
use crate::git::tracked::local_path;
use crate::pattern::Match;
use anyhow::{ensure, Result};
use cowwt_decide::Fit;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 构造在目标的上下文里执行 git 的命令。
pub(crate) type Ask<'a> = &'a dyn Fn() -> Command;

/// 一个条目为什么被忽略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ignored {
    /// 它自己被忽略，git 不会再看里面，其中的内容不可能例外。
    Whole,
    /// 匹配的是目录里的内容（`dir/*`、`dir/**`），后面的规则可以排除其中一部分。
    Contents,
    No,
}

/// 要不要深入未跟踪目录 `rel` 查找缓存：只有带斜杠的模式值得。
pub(crate) fn may_contain(rel: &Path, cfg: &Config) -> bool {
    let name = slashed(rel);
    rel.file_name() != Some(".git".as_ref())
        && cfg
            .include
            .iter()
            .any(|p| !p.is_floating() && p.matches(&name) == Match::Prefix)
}

/// 目标：已解析的索引，以及源码所在的目录。
pub(crate) struct Judge<'a> {
    pub ask: Ask<'a>,
    pub index: &'a Index,
    /// 源码已经写出时，里面已有的内容也算数。
    pub present: Option<&'a Path>,
    pub cfg: &'a Config,
}

impl Judge<'_> {
    /// 逐项判断。`items` 是相对路径与是不是目录。
    pub fn fits(&self, items: &[(PathBuf, bool)]) -> Result<Vec<Fit>> {
        let mut out: Vec<Option<Fit>> = items
            .iter()
            .map(|(rel, is_dir)| self.by_place(rel, *is_dir))
            .collect();
        let open: Vec<usize> = (0..items.len()).filter(|&i| out[i].is_none()).collect();
        // 目录名要带结尾斜杠，这样即使目标中还不存在，`node_modules/` 这类规则也能匹配。
        let names: Vec<String> = open.iter().map(|&i| asked_as(&items[i])).collect();
        let answers = match ignored(self.ask, &names) {
            Ok(found) => found,
            // 有一个路径让 git 拒绝回答整批，改为逐个询问，只跳过出错的那一个。
            Err(_) => names
                .iter()
                .map(|name| {
                    let alone = ignored(self.ask, std::slice::from_ref(name));
                    alone.map_or(Ignored::No, |found| found[0])
                })
                .collect(),
        };
        for (i, answer) in open.into_iter().zip(answers) {
            out[i] = Some(match answer {
                Ignored::Whole => Fit::Whole,
                Ignored::Contents if items[i].1 => Fit::Partly,
                Ignored::Contents => Fit::Whole,
                Ignored::No => Fit::NotIgnored,
            });
        }
        Ok(out.into_iter().flatten().collect())
    }

    /// 与忽略规则无关的结论，不必询问 git。
    fn by_place(&self, rel: &Path, is_dir: bool) -> Option<Fit> {
        let name = slashed(rel);
        for dir in rel.ancestors().skip(1).map(slashed) {
            if let Some(i) = self.find(&dir) {
                return Some(if self.index.entries[i].is_submodule() {
                    Fit::Submodule
                } else {
                    Fit::Blocked
                });
            }
        }
        if self.find(&name).is_some() || self.has_inside(&name) {
            return Some(Fit::Occupied);
        }
        if let Some(root) = self.present {
            if parents(root, rel) == Parents::Blocked {
                return Some(Fit::Blocked);
            }
            if root.join(rel).symlink_metadata().is_ok() {
                return Some(Fit::Occupied);
            }
        }
        let exists = |dir: &Path| {
            self.has_inside(&slashed(dir)) || self.present.is_some_and(|at| at.join(dir).is_dir())
        };
        let reaches = |dir: &Path| dir.as_os_str().is_empty() || exists(dir);
        // 已跟踪的目录都会看，未跟踪的只按带斜杠的模式深入。单个文件不受此限。
        let mut above = rel.ancestors().skip(1).take_while(|dir| !reaches(dir));
        (is_dir && !above.all(|dir| may_contain(dir, self.cfg))).then_some(Fit::Unreachable)
    }

    /// 恰好叫这个名字的条目。
    fn find(&self, name: &str) -> Option<usize> {
        let entries = &self.index.entries;
        let i = entries.partition_point(|e| e.path.as_slice() < name.as_bytes());
        entries.get(i).filter(|e| e.path == name.as_bytes())?;
        Some(i)
    }

    /// 有条目在这个目录里面。
    fn has_inside(&self, name: &str) -> bool {
        let prefix = format!("{name}/");
        let entries = &self.index.entries;
        let i = entries.partition_point(|e| e.path.as_slice() < prefix.as_bytes());
        entries
            .get(i)
            .is_some_and(|e| e.path.starts_with(prefix.as_bytes()))
    }
}

/// 询问时用的名字。
pub(crate) fn asked_as((rel, is_dir): &(PathBuf, bool)) -> String {
    slashed(rel) + if *is_dir { "/" } else { "" }
}

pub(crate) fn ignored(ask: Ask, names: &[String]) -> Result<Vec<Ignored>> {
    let found = matching(ask, names)?;
    Ok(found.into_iter().map(|(verdict, _)| verdict).collect())
}

/// 同 [`ignored`]，并给出匹配的规则所在的文件；没有匹配时为空。
pub(crate) fn matching(ask: Ask, names: &[String]) -> Result<Vec<(Ignored, PathBuf)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let input: String = names.iter().map(|n| n.clone() + "\0").collect();
    let out = pipe(
        ask().args(["check-ignore", "-z", "-v", "-n", "--stdin"]),
        input.into_bytes(),
        &[0, 1],
    )?;
    // 每个条目输出“来源、行号、规则、路径”四段，顺序与输入一致。
    let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
    let found: Vec<(Ignored, PathBuf)> = names
        .iter()
        .zip(fields.as_chunks::<4>().0)
        .map_while(|(name, group)| {
            let found = (verdict(group[2]), local_path(group[0]));
            (group[3] == name.as_bytes()).then_some(found)
        })
        .collect();
    ensure!(
        found.len() == names.len(),
        "unexpected output from git check-ignore"
    );
    Ok(found)
}

fn verdict(rule: &[u8]) -> Ignored {
    if rule.is_empty() || rule.starts_with(b"!") {
        return Ignored::No;
    }
    let rule = rule.strip_suffix(b"/").unwrap_or(rule);
    let last = rule.rsplit(|&b| b == b'/').next().unwrap_or_default();
    // 只由星号组成的末段能匹配空名字，因此带斜杠的目录名也会命中它。
    if last.iter().all(|&b| b == b'*') {
        Ignored::Contents
    } else {
        Ignored::Whole
    }
}
