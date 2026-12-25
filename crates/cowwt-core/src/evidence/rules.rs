//! 检出规则：哪些配置和属性会让磁盘内容不同于对象内容。

use super::Workspace;
use crate::config::user_home;
use crate::git::cmd::{capture, pipe};
use crate::git::index::Index;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use xxhash_rust::xxh3::Xxh3;

pub const ATTRIBUTES: &str = ".gitattributes";
const LFS_CONFIG: &[u8] = b".lfsconfig";
/// 设置后 LFS 不下载内容，检出得到的是指针。
const LFS_SKIP_ENV: &str = "GIT_LFS_SKIP_SMUDGE";
/// 依次查询的属性，顺序与 [`Rules::class`] 的解读一致。
const QUERIED: [&str; 6] = [
    "text",
    "crlf",
    "eol",
    "ident",
    "working-tree-encoding",
    "filter",
];

/// 文件在检出时会经过的处理，决定用什么方法核对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// 磁盘内容就是对象内容。
    Raw,
    /// 换行、`$Id$` 或编码转换，由 git 给出预期结果。
    Converted,
    /// Git LFS：对象是指针，磁盘上是真实内容。
    Lfs,
    /// 其他自定义过滤器，只能交给 git 检出。
    Custom,
}

#[derive(Debug, Clone)]
pub struct Rules {
    digest: u128,
    config: HashMap<String, String>,
    /// 配置了检出过滤命令的驱动。
    drivers: HashSet<String>,
    /// 存在任何属性设置，需要逐个文件查询。
    has_attributes: bool,
    /// LFS 可能只取回部分文件。
    partial_lfs: bool,
}

fn truthy(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "true" | "yes" | "on" | "1"
    )
}

/// 会改变检出内容的配置项。
fn matters(key: &str) -> bool {
    const KEYS: [&str; 5] = [
        "core.autocrlf",
        "core.eol",
        "core.symlinks",
        "core.attributesfile",
        "core.sparsecheckout",
    ];
    KEYS.contains(&key) || key.starts_with("filter.") || key.starts_with("lfs.fetch")
}

fn default_attributes_file(config: &HashMap<String, String>) -> PathBuf {
    if let Some(path) = config.get("core.attributesfile") {
        return match path.strip_prefix("~/") {
            Some(rest) => user_home().join(rest),
            None => path.into(),
        };
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| user_home().join(".config"), PathBuf::from)
        .join("git/attributes")
}

impl Rules {
    /// `cmd` 必须处在目标工作区的上下文里，这样条件包含与私有配置都会计入。
    pub fn read(mut cmd: Command, common_dir: &Path, root: &Path, index: &Index) -> Result<Self> {
        // 一次取回全部配置以及属性文件的位置，省去多个子进程。
        let out = capture(cmd.args(["var", "-l"]))?;
        let mut h = Xxh3::new();
        let mut config = HashMap::new();
        let mut files = vec![common_dir.join("info/attributes")];
        let mut global = None;
        for line in String::from_utf8_lossy(&out).lines() {
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            match key {
                "GIT_ATTR_SYSTEM" => files.push(value.into()),
                "GIT_ATTR_GLOBAL" => global = Some(PathBuf::from(value)),
                _ => {
                    // 节名与变量名已是小写；中间的驱动名区分大小写。
                    if matters(key) {
                        h.update(line.as_bytes());
                        h.update(b"\0");
                        config.insert(key.to_owned(), value.to_owned());
                    }
                }
            }
        }
        files.push(global.unwrap_or_else(|| default_attributes_file(&config)));

        let mut has_attributes = false;
        for file in &files {
            let text = std::fs::read(file).unwrap_or_default();
            has_attributes |= !text.is_empty();
            h.update(&(text.len() as u64).to_le_bytes());
            h.update(&text);
        }
        let mut partial_lfs = config.keys().any(|k| k.starts_with("lfs.fetch"));
        for (i, entry) in index.entries.iter().enumerate() {
            let is_attributes = super::attributes::is_attributes_file(&entry.path);
            let is_lfs_config = entry.path == LFS_CONFIG;
            if is_attributes || is_lfs_config {
                h.update(&entry.path);
                h.update(b"\0");
                h.update(index.oid(i));
            }
            has_attributes |= is_attributes;
            if is_lfs_config {
                partial_lfs |= std::fs::read_to_string(root.join(".lfsconfig"))
                    .map_or(true, |t| t.to_ascii_lowercase().contains("fetch"));
            }
        }
        let skip = std::env::var(LFS_SKIP_ENV).unwrap_or_default();
        h.update(skip.as_bytes());
        partial_lfs |= !skip.is_empty() && skip != "0" && !skip.eq_ignore_ascii_case("false");

        let drivers = config
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .filter_map(|(k, _)| {
                let rest = k.strip_prefix("filter.")?;
                rest.strip_suffix(".smudge")
                    .or_else(|| rest.strip_suffix(".process"))
            })
            .map(str::to_owned)
            .collect();
        Ok(Self {
            digest: h.digest128(),
            config,
            drivers,
            has_attributes,
            partial_lfs,
        })
    }

    pub fn digest(&self) -> u128 {
        self.digest
    }

    pub fn is_sparse(&self) -> bool {
        self.config
            .get("core.sparsecheckout")
            .is_some_and(|v| truthy(v))
    }

    /// 符号链接是否检出为真正的链接；否则是内容为链接目标的普通文件。
    pub fn real_symlinks(&self) -> bool {
        self.config.get("core.symlinks").is_none_or(|v| truthy(v))
    }

    fn autocrlf(&self) -> bool {
        self.config.get("core.autocrlf").is_some_and(|v| truthy(v))
    }

    /// 没有属性指定换行时，文本文件在检出时是否写成 CRLF。
    fn writes_crlf(&self) -> bool {
        if let Some(v) = self.config.get("core.autocrlf") {
            if truthy(v) {
                return true;
            }
            if v.eq_ignore_ascii_case("input") {
                return false;
            }
        }
        match self.config.get("core.eol").map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == "crlf" => true,
            Some(v) if v == "lf" => false,
            _ => cfg!(windows),
        }
    }

    fn lfs_downloads(&self) -> bool {
        !self.partial_lfs
            && ["filter.lfs.smudge", "filter.lfs.process"]
                .iter()
                .filter_map(|k| self.config.get(*k))
                .all(|v| v.starts_with("git-lfs ") && !v.contains("--skip"))
    }

    /// 属性取值依次对应 [`QUERIED`]。无法确定的一律归为需要 git 判断。
    fn class(&self, values: &[&str]) -> Class {
        const UNSPECIFIED: &str = "unspecified";
        const UNSET: &str = "unset";
        let [text, crlf, eol, ident, encoding, filter] = values else {
            return Class::Custom;
        };
        if self.drivers.contains(*filter) {
            return match *filter {
                "lfs" if self.lfs_downloads() => Class::Lfs,
                _ => Class::Custom,
            };
        }
        let off = |v: &str| v == UNSPECIFIED || v == UNSET;
        if !off(ident) || !off(encoding) || *crlf != UNSPECIFIED {
            return Class::Converted;
        }
        let crlf = match (*text, *eol) {
            (UNSET, _) => false,
            (_, "crlf") => true,
            (_, "lf") => false,
            (UNSPECIFIED, UNSPECIFIED) => self.autocrlf(),
            _ => self.writes_crlf(),
        };
        if crlf {
            Class::Converted
        } else {
            Class::Raw
        }
    }

    /// 逐个文件判断核对方式。`paths` 均为普通文件。
    pub fn classify(&self, workspace: &Workspace, paths: &[&[u8]]) -> Result<Vec<Class>> {
        if paths.is_empty() || !self.has_attributes {
            let same = if self.autocrlf() {
                Class::Converted
            } else {
                Class::Raw
            };
            return Ok(vec![same; paths.len()]);
        }
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path);
            input.push(0);
        }
        let out = pipe(
            workspace
                .git()?
                .args(["check-attr", "-z", "--stdin"])
                .args(QUERIED),
            input,
            &[0],
        )?;
        // 每个属性输出“路径、属性名、取值”三段，顺序与输入一致。
        let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
        let mut classes = Vec::with_capacity(paths.len());
        for (path, group) in paths.iter().zip(fields.chunks(QUERIED.len() * 3)) {
            anyhow::ensure!(
                group.len() == QUERIED.len() * 3 && group[0] == *path,
                "unexpected output from git check-attr"
            );
            let values: Vec<&str> = group
                .chunks(3)
                .map(|c| std::str::from_utf8(c[2]).unwrap_or_default())
                .collect();
            classes.push(self.class(&values));
        }
        anyhow::ensure!(
            classes.len() == paths.len(),
            "unexpected output from git check-attr"
        );
        Ok(classes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(config: &[(&str, &str)]) -> Rules {
        let config: HashMap<_, _> = config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let drivers = ["lfs", "x"]
            .into_iter()
            .filter(|d| config.contains_key(&format!("filter.{d}.smudge")))
            .map(String::from)
            .collect();
        Rules {
            digest: 0,
            config,
            drivers,
            has_attributes: true,
            partial_lfs: false,
        }
    }

    #[test]
    fn picks_the_way_to_verify() {
        const N: &str = "unspecified";
        let plain = rules(&[("core.eol", "lf")]);
        let auto = rules(&[("core.autocrlf", "true")]);
        for (rules, values, want) in [
            (&plain, [N; 6], Class::Raw),
            (&plain, ["auto", N, N, N, N, N], Class::Raw),
            (&plain, ["set", N, "crlf", N, N, N], Class::Converted),
            (&plain, [N, N, N, "set", N, N], Class::Converted),
            (&plain, [N, N, N, N, "UTF-16", N], Class::Converted),
            (&plain, [N, N, N, N, N, "missing"], Class::Raw),
            (&auto, [N; 6], Class::Converted),
            (&auto, ["unset", N, N, N, N, N], Class::Raw),
            (&auto, ["auto", N, "lf", N, N, N], Class::Raw),
        ] {
            assert_eq!(rules.class(&values), want, "{values:?}");
        }
        let lfs = [N, N, N, N, N, "lfs"];
        let with = |v| rules(&[("filter.lfs.smudge", v), ("filter.x.smudge", "x")]);
        assert_eq!(with("git-lfs smudge -- %f").class(&lfs), Class::Lfs);
        assert_eq!(with("git-lfs smudge --skip %f").class(&lfs), Class::Custom);
        assert_eq!(with("").class(&[N, N, N, N, N, "x"]), Class::Custom);
    }
}
