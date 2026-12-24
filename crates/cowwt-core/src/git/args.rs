//! `git worktree add` 参数解析。
//!
//! 只接受确切认识的写法；任何不认识的选项都返回 `None`，由调用方原样交给 git，
//! 这样新版 git 增加选项时行为不会被改变。

use std::ffi::{OsStr, OsString};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AddArgs {
    pub path: OsString,
    pub commitish: Option<OsString>,
    /// `-b` 或 `-B` 指定的分支名。
    pub branch: Option<OsString>,
    /// 是否使用了 `-B`。
    pub reset_branch: bool,
    pub detach: bool,
    pub quiet: bool,
    /// 转发给 git 的参数，已去掉与 `--no-checkout` 冲突的 `--checkout`。
    pub forward: Vec<OsString>,
}

const PLAIN_LONG: &[&str] = &[
    "--force",
    "--detach",
    "--lock",
    "--track",
    "--no-track",
    "--guess-remote",
    "--no-guess-remote",
    "--relative-paths",
    "--no-relative-paths",
    "--quiet",
];

impl AddArgs {
    pub fn parse(args: &[OsString]) -> Option<Self> {
        let mut out = Self::default();
        let mut positional: Vec<OsString> = Vec::new();
        let mut only_positional = false;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let bytes = arg.as_encoded_bytes();
            if only_positional || !bytes.starts_with(b"-") || bytes == b"-" {
                positional.push(arg.clone());
                out.forward.push(arg.clone());
                continue;
            }
            let text = arg.to_str()?;
            match text {
                "--" => only_positional = true,
                "--checkout" => continue,
                "--reason" => {
                    out.forward.push(arg.clone());
                    out.forward.push(it.next()?.clone());
                    continue;
                }
                _ if text.starts_with("--reason=") => {}
                _ if PLAIN_LONG.contains(&text) => {
                    out.quiet |= text == "--quiet";
                    out.detach |= text == "--detach";
                }
                _ if text.starts_with("--") => return None,
                _ => {
                    out.forward.push(arg.clone());
                    if out.short_cluster(&text[1..])? {
                        let value = it.next()?.clone();
                        out.forward.push(value.clone());
                        out.branch = Some(value);
                    }
                    continue;
                }
            }
            out.forward.push(arg.clone());
        }
        let mut positional = positional.into_iter();
        out.path = positional.next()?;
        out.commitish = positional.next();
        if positional.next().is_some() || out.path.is_empty() {
            return None;
        }
        Some(out)
    }

    /// 解析 `-fb name`、`-bname` 这类短选项簇；返回分支名是否在下一个参数里。
    fn short_cluster(&mut self, cluster: &str) -> Option<bool> {
        for (i, c) in cluster.char_indices() {
            match c {
                'f' => {}
                'd' => self.detach = true,
                'q' => self.quiet = true,
                'b' | 'B' => {
                    self.reset_branch = c == 'B';
                    let rest = &cluster[i + 1..];
                    if rest.is_empty() {
                        return Some(true);
                    }
                    self.branch = Some(rest.into());
                    return Some(false);
                }
                _ => return None,
            }
        }
        Some(false)
    }

    /// 本次调用可能新建或重置的分支名：显式给出，或由目录名推断。
    pub fn candidate_branch(&self) -> Option<OsString> {
        if self.branch.is_some() {
            return self.branch.clone();
        }
        if self.detach {
            return None;
        }
        let base = std::path::Path::new(&self.path)
            .file_name()
            .map(OsStr::to_owned);
        // 给出了 commit-ish 时，git 可能据此从远端分支推断出同名本地分支。
        self.commitish.clone().or(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &[&str]) -> Option<AddArgs> {
        AddArgs::parse(&s.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn typical_forms() {
        let a = parse(&["-b", "feat/a", "../a", "origin/main"]).unwrap();
        assert_eq!(a.branch.unwrap(), "feat/a");
        assert_eq!(a.path, "../a");
        assert_eq!(a.commitish.unwrap(), "origin/main");

        let a = parse(&["../a", "-fBx", "-q", "--checkout"]).unwrap();
        assert!(a.reset_branch && a.quiet);
        assert_eq!(a.branch.unwrap(), "x");
        assert!(!a.forward.contains(&"--checkout".into()));

        let a = parse(&["--lock", "--reason", "why", "--", "-odd"]).unwrap();
        assert_eq!(a.path, "-odd");
        assert_eq!(a.forward.len(), 5);
    }

    #[test]
    fn unknown_or_special_forms_are_passed_through() {
        for args in [
            &["--no-checkout", "x"][..],
            &["--orphan", "x"],
            &["--orph", "x"],
            &["--future-flag", "x"],
            &["-z", "x"],
            &["-b"],
            &["a", "b", "c"],
            &[""],
            &[],
        ] {
            assert!(parse(args).is_none(), "{args:?}");
        }
    }
}
