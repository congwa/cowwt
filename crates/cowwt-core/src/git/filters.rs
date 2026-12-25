//! 用户自定义的检出过滤器。
//!
//! 过滤器可能依赖自己在哪个目录里执行，因此不能让它在私有目录里运行：先关掉它们检出其余文件，
//! 再到真正的目标目录里执行，只把结果写进私有目录。

use super::cmd::{self, exit_code};
use super::index::{write_locked, HashKind, Index};
use super::tracked::local_path;
use crate::evidence::is_custom_filter;
use crate::fs::{Anchor, Stat};
use crate::txn::discard_staged;
use anyhow::{bail, ensure, Result};
use cowwt_git_shim::lang::pick;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// 与检出有关、需要在动手之前知道的配置。
#[derive(Debug, Default)]
pub struct Filters {
    /// 驱动名与它在检出时执行的命令。不含标准的 Git LFS，它不关心所在的目录。
    drivers: BTreeMap<String, Vec<String>>,
    /// `core.trustctime` 为假：git 不比较 ctime。
    pub ignores_ctime: bool,
}

impl Filters {
    /// `cmd` 必须处在目标工作区的上下文里。
    pub fn read(mut cmd: Command) -> Result<Self> {
        let keys = r"^(filter\..*\.(smudge|process)|core\.trustctime)$";
        // 没有匹配项时退出码为 1，属于正常情况。
        let out = cmd::pipe(
            cmd.args(["config", "-z", "--get-regexp", keys]),
            Vec::new(),
            &[0, 1],
        )?;
        let mut last = BTreeMap::new();
        for item in String::from_utf8_lossy(&out).split('\0') {
            let (key, value) = item.split_once('\n').unwrap_or((item, ""));
            last.insert(key.to_owned(), value.to_owned());
        }
        let mut out = Self::default();
        for (key, value) in last {
            if key == "core.trustctime" {
                out.ignores_ctime =
                    matches!(&*value.to_ascii_lowercase(), "false" | "no" | "off" | "0");
                continue;
            }
            let Some(name) = key
                .strip_prefix("filter.")
                .and_then(|rest| rest.rsplit_once('.'))
                .map(|(name, _)| name)
            else {
                continue;
            };
            if is_custom_filter(&key, &value) {
                out.drivers.entry(name.to_owned()).or_default().push(value);
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.drivers.is_empty()
    }

    /// 让 `cmd` 写出未经过滤的内容。
    pub fn disable(&self, cmd: &mut Command) -> Result<()> {
        for name in self.drivers.keys() {
            // `-c` 以第一个等号分隔名字与取值。
            ensure!(!name.contains('='), "unsupported filter name {name}");
            for item in ["smudge=", "process=", "required=false"] {
                cmd.arg("-c").arg(format!("filter.{name}.{item}"));
            }
        }
        Ok(())
    }

    /// 命令里提到了仓库中的文件，例如 `./tools/smudge.sh`：目标里必须先有它。
    fn need_tracked(&self, index: &Index) -> bool {
        let mut words = HashSet::new();
        for command in self.drivers.values().flatten() {
            let split = |c: char| c.is_whitespace() || "'\"`;|&()<>=$".contains(c);
            for word in command.split(split) {
                // `$(git rev-parse --show-toplevel)/tools/x` 一类的写法，前面还有别的部分。
                let mut rest = Some(word);
                while let Some(path) = rest {
                    words.insert(path.trim_start_matches("./").as_bytes());
                    rest = path.split_once('/').map(|(_, tail)| tail);
                }
            }
        }
        index
            .entries
            .iter()
            .any(|e| words.contains(e.path.as_slice()))
    }
}

/// 重新检出 `tree` 中需要过滤的文件，并更新私有索引；返回退出码。
///
/// `git` 构造处在给定工作区里的命令，`target` 是真正的目标目录。
pub fn apply(
    filters: &Filters,
    git: &dyn Fn(&Path) -> Command,
    hash: HashKind,
    tree: &Path,
    index: &Path,
    target: &Anchor,
) -> Result<i32> {
    let mut parsed = Index::parse(std::fs::read(index)?, hash)?;
    if filters.need_tracked(&parsed) {
        bail!(pick(
            "检出过滤器引用了仓库里的文件",
            "a checkout filter refers to a file in the repository"
        ));
    }
    let list: Vec<usize> = (0..parsed.entries.len())
        .filter(|&i| {
            let entry = &parsed.entries[i];
            // 稀疏检出时没有写出的文件不必处理。
            entry.is_regular()
                && tree
                    .join(local_path(&entry.path))
                    .symlink_metadata()
                    .is_ok()
        })
        .collect();
    let names = |list: &[usize]| -> Vec<u8> {
        list.iter()
            .flat_map(|&i| [&*parsed.entries[i].path, b"\0"].concat())
            .collect()
    };
    let out = cmd::pipe(
        git(tree).args(["check-attr", "-z", "--stdin", "filter"]),
        names(&list),
        &[0],
    )?;
    // 每个文件输出“路径、属性名、取值”三段，顺序与输入一致。
    let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
    ensure!(
        fields.as_chunks::<3>().0.len() == list.len(),
        "unexpected output from git check-attr"
    );
    let filtered: Vec<usize> = list
        .into_iter()
        .zip(fields.as_chunks::<3>().0)
        .filter(|(_, group)| {
            std::str::from_utf8(group[2]).is_ok_and(|v| filters.drivers.contains_key(v))
        })
        .map(|(i, _)| i)
        .collect();
    if filtered.is_empty() {
        return Ok(0);
    }
    let input = names(&filtered);
    for &i in &filtered {
        discard_staged(tree, &local_path(&parsed.entries[i].path))?;
    }

    let mut prefix = OsString::from("--prefix=");
    prefix.push(tree);
    prefix.push("/");
    let mut cmd = git(target.path());
    // 相对当前目录，而当前目录就是最初打开的那个。
    cmd.env("GIT_WORK_TREE", ".");
    #[cfg(unix)]
    target.enter(&mut cmd)?;
    let mut child = cmd
        .arg("checkout-index")
        .arg(prefix)
        .args(["-z", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // git 提前退出时写入会失败，以它的退出码为准。
        let _ = stdin.write_all(&input);
    }
    let code = exit_code(child.wait()?);
    if code != 0 {
        return Ok(code);
    }
    for i in filtered {
        let st = Stat::read(&tree.join(local_path(&parsed.entries[i].path)))?;
        parsed.adopt(i, &st);
    }
    write_locked(index, &parsed.patched())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_that_use_tracked_files() {
        let mut data = b"DIRC\0\0\0\x02\0\0\0\x01".to_vec();
        data.extend([0u8; 40]);
        data[12 + 24..12 + 28].copy_from_slice(&0o100644u32.to_be_bytes());
        data.extend([1u8; 20]);
        data.extend(10u16.to_be_bytes());
        data.extend(b"tools/x.sh");
        data.extend([0u8; 8]);
        data.extend([0u8; 20]);
        let index = Index::parse(data, HashKind::Sha1).unwrap();
        for (command, want) in [
            ("./tools/x.sh %f", true),
            ("sh -c 'tools/x.sh'", true),
            ("\"$(git rev-parse --show-toplevel)/tools/x.sh\"", true),
            ("x.sh", false),
            ("git-crypt smudge", false),
        ] {
            let filters = Filters {
                drivers: [("d".to_owned(), vec![command.to_owned()])].into(),
                ignores_ctime: false,
            };
            assert_eq!(filters.need_tracked(&index), want, "{command}");
        }
    }
}
