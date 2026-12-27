//! 缓存重定位：把缓存里指向源工作区的绝对路径改到新工作区。
//!
//! 不处理会造成两类问题：工具在新目录里找不到自己，或者更糟——悄悄读写源目录。

mod cargo_target;
mod node_modules;
mod venv;

use crate::config::Relocate;
use crate::fs::{canonical, replace_link, rewrite_preserving, TreeScan};
use crate::txn;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// 需要改写的文本文件都很小；更大的文件多半是数据，不去碰它。
const MAX_TEXT: u64 = 1 << 20;

/// 工作区搬迁关系。
#[derive(Debug, Clone)]
pub struct Move {
    from: Vec<PathBuf>,
    to: PathBuf,
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Move {
    pub fn new(from: &Path, to: &Path) -> Self {
        let to = canonical(to);
        let mut roots = vec![canonical(from)];
        if !roots.contains(&from.to_path_buf()) {
            roots.push(from.to_path_buf());
        }
        // macOS 的 /tmp、/var、/etc 是指向 /private 的链接，工具可能记录任意一种写法。
        if cfg!(target_os = "macos") {
            if let Ok(rest) = roots[0].strip_prefix("/private") {
                let short = Path::new("/").join(rest);
                if !roots.contains(&short) {
                    roots.push(short);
                }
            }
        }
        // 较长的写法先匹配。
        roots.sort_by_key(|r| std::cmp::Reverse(r.as_os_str().len()));
        let mut pairs = Vec::new();
        for root in &roots {
            for (old, new) in spellings(root).into_iter().zip(spellings(&to)) {
                pairs.push((old.into_bytes(), new.into_bytes()));
            }
        }
        pairs.dedup();
        Self {
            from: roots,
            to,
            pairs,
        }
    }

    /// 替换文本中所有完整出现的源路径；没有变化时返回 `None`。
    pub fn rewrite(&self, text: &[u8]) -> Option<Vec<u8>> {
        let mut out: Option<Vec<u8>> = None;
        for (old, new) in &self.pairs {
            let current = out.as_deref().unwrap_or(text);
            if let Some(next) = replace_path(current, old, new) {
                out = Some(next);
            }
        }
        out
    }

    pub fn mentioned_in(&self, text: &[u8]) -> bool {
        self.pairs
            .iter()
            .any(|(old, _)| find_path(text, old, 0).is_some())
    }

    /// 位于源工作区内的绝对路径换算到新工作区。
    pub fn retarget(&self, path: &Path) -> Option<PathBuf> {
        let rest = self.from.iter().find_map(|r| path.strip_prefix(r).ok())?;
        Some(self.to.join(rest))
    }

    /// 只匹配工作区里的某个子路径，并把它抹去；用于判断剩余内容是否还引用工作区。
    fn eraser(&self, rel: &Path) -> Self {
        let from: Vec<PathBuf> = self.from.iter().map(|p| p.join(rel)).collect();
        let pairs = from
            .iter()
            .flat_map(|root| spellings(root))
            .map(|old| (old.into_bytes(), Vec::new()))
            .collect();
        Self {
            from,
            to: PathBuf::new(),
            pairs,
        }
    }
}

/// 同一路径在不同文件里的写法：Windows 上还包括正斜杠与转义后的反斜杠。
fn spellings(path: &Path) -> Vec<String> {
    let native = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        vec![
            native.replace('\\', "\\\\"),
            native.replace('\\', "/"),
            native,
        ]
    } else {
        vec![native]
    }
}

/// 可以出现在文件名里的字符；路径两侧若紧邻它们，说明匹配到的只是更长名字的一部分。
fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') || b >= 0x80
}

/// 从 `start` 起查找完整出现的路径。
fn find_path(text: &[u8], path: &[u8], start: usize) -> Option<usize> {
    if path.is_empty() {
        return None;
    }
    let mut at = start;
    while at + path.len() <= text.len() {
        // 先定位首字节再比较全文，避免逐窗口比较。
        let step = text[at..].iter().position(|&b| b == path[0])?;
        at += step;
        if text[at..].starts_with(path) {
            let before = at.checked_sub(1).map(|i| text[i]);
            let after = text.get(at + path.len()).copied();
            // `file:///a` 里路径前面是 `//`，仍是完整路径；`/x/a` 里的 `/a` 则不是。
            let clean_start = match before {
                None => true,
                Some(b'/') => text[..at].ends_with(b"//"),
                Some(b) => !is_name_byte(b),
            };
            if clean_start && !after.is_some_and(is_name_byte) {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

fn replace_path(text: &[u8], old: &[u8], new: &[u8]) -> Option<Vec<u8>> {
    let mut hit = find_path(text, old, 0)?;
    let mut out = Vec::with_capacity(text.len() + new.len());
    let mut copied = 0;
    loop {
        out.extend_from_slice(&text[copied..hit]);
        out.extend_from_slice(new);
        copied = hit + old.len();
        match find_path(text, old, copied) {
            Some(next) => hit = next,
            None => break,
        }
    }
    out.extend_from_slice(&text[copied..]);
    Some(out)
}

/// 一个刚克隆好、还在暂存区里的缓存目录。
///
/// 改写时它不在最终位置：读写文件用 `at`，写进文件的路径由 `mv` 按最终位置换算。
pub struct Cache<'a> {
    /// 缓存在工作区里的相对路径。
    pub rel: &'a Path,
    /// 缓存目录当前所在的位置。
    pub at: &'a Path,
    pub scan: &'a TreeScan,
    /// 从源工作区到新工作区最终位置的换算关系。
    pub mv: &'a Move,
}

impl Cache<'_> {
    /// 读取小型文本文件；二进制、过大或已消失的文件返回 `None`。
    fn text(&self, rel: &Path) -> Option<Vec<u8>> {
        let path = self.at.join(rel);
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_TEXT {
            return None;
        }
        let data = std::fs::read(path).ok()?;
        (!data.contains(&0)).then_some(data)
    }

    /// 改写单个文本文件中的路径，返回是否有变化。
    fn rewrite_text(&self, rel: &Path) -> Result<bool> {
        let Some(new) = self.text(rel).and_then(|t| self.mv.rewrite(&t)) else {
            return Ok(false);
        };
        self.write(rel, &new)?;
        Ok(true)
    }

    /// 写入新内容，保留修改时间与权限。
    fn write(&self, rel: &Path, data: &[u8]) -> Result<()> {
        Ok(rewrite_preserving(&self.at.join(rel), data)?)
    }

    fn remove(&self, rel: &Path) -> Result<()> {
        txn::discard_staged(self.at, rel)
    }
}

/// 某一类缓存的重定位规则。新增生态只需实现它并登记到 [`RELOCATORS`]。
trait Relocator: Sync {
    fn enabled(&self, cfg: &Relocate) -> bool;
    /// 返回改动的文件数。
    fn run(&self, cache: &Cache) -> Result<usize>;
}

const RELOCATORS: &[&dyn Relocator] = &[
    &Links,
    &venv::PythonVenv,
    &cargo_target::CargoTarget,
    &node_modules::NodeModules,
];

pub fn relocate(cache: &Cache, cfg: &Relocate) -> Result<usize> {
    let mut changed = 0;
    for rule in RELOCATORS.iter().filter(|r| r.enabled(cfg)) {
        changed += rule.run(cache)?;
    }
    Ok(changed)
}

/// 绝对符号链接与 Windows 目录联接：指向源工作区的一律改到新工作区。
struct Links;

impl Relocator for Links {
    fn enabled(&self, cfg: &Relocate) -> bool {
        cfg.links
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        let mut changed = 0;
        for (rel, target) in &cache.scan.links {
            if !target.is_absolute() {
                continue;
            }
            let Some(new) = cache.mv.retarget(target) else {
                continue;
            };
            replace_link(&cache.at.join(rel), &new)?;
            changed += 1;
        }
        Ok(changed)
    }
}

/// 测试用：把 `/a/b` 写成本平台的绝对路径。
#[cfg(test)]
fn native(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{}", path.replace('/', "\\"))
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(text: &str, old: &str, new: &str) -> Option<String> {
        replace_path(text.as_bytes(), old.as_bytes(), new.as_bytes())
            .map(|v| String::from_utf8(v).unwrap())
    }

    #[test]
    fn replaces_only_whole_paths() {
        assert_eq!(
            rep("#!/r/a/.venv/bin/python\n", "/r/a", "/r/b").unwrap(),
            "#!/r/b/.venv/bin/python\n"
        );
        assert_eq!(
            rep("file:///r/a x=/r/a:/r/a/y", "/r/a", "/w").unwrap(),
            "file:///w x=/w:/w/y"
        );
        assert_eq!(rep("/r/a-2/x /r/ab /r/a.b /q/r/a/x", "/r/a", "/w"), None);
    }

    #[test]
    fn new_path_may_contain_old_path() {
        assert_eq!(
            rep("/r/x /r", "/r", "/r/.claude/worktrees/w").unwrap(),
            "/r/.claude/worktrees/w/x /r/.claude/worktrees/w"
        );
    }
}
