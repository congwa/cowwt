//! 缓存重定位：把缓存里指向源工作区的绝对路径改到新工作区。
//!
//! 不处理会造成两类问题：工具在新目录里找不到自己，或者更糟——悄悄读写源目录。

#[cfg(unix)]
mod aliases;
mod binary;
mod cargo_target;
mod next_build;
mod node_modules;
mod type_checks;
mod venv;

use crate::config::Relocate;
use crate::fs::{canonical, replace_link, rewrite_preserving, TreeScan};
use crate::txn;
use anyhow::Result;
use std::path::{Component, Path, PathBuf};

/// 需要改写的文本文件都很小；更大的文件多半是数据，不去碰它。
const MAX_TEXT: u64 = 1 << 20;

/// 工作区搬迁关系。
#[derive(Debug, Clone)]
pub struct Move {
    /// 源工作区的真实位置，其中不含链接。
    root: PathBuf,
    from: Vec<PathBuf>,
    to: PathBuf,
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    /// 根目录所在的设备与编号，用来辨认它的其他写法。
    #[cfg(unix)]
    id: Option<(u64, u64)>,
    /// 源工作区里还有别的不受跟踪的内容，它们没有一起搬。
    pub leaves_behind: bool,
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
        let root = roots[0].clone();
        let mut out = Self {
            #[cfg(unix)]
            id: root.metadata().ok().map(|meta| {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            }),
            root,
            from: Vec::new(),
            to,
            pairs: Vec::new(),
            leaves_behind: false,
        };
        out.recognize(roots);
        out
    }

    /// 源工作区还可以写成 `more`。
    fn recognize(&mut self, more: Vec<PathBuf>) {
        for root in more {
            if !self.from.contains(&root) {
                self.from.push(root);
            }
        }
        // 较长的写法先匹配。
        self.from
            .sort_by_key(|r| std::cmp::Reverse(r.as_os_str().len()));
        self.pairs.clear();
        for root in &self.from {
            for (old, new) in spellings(root).into_iter().zip(spellings(&self.to)) {
                self.pairs.push((old.into_bytes(), new.into_bytes()));
            }
        }
        self.pairs.dedup();
    }

    /// 从工具写下的文本里找出源工作区的其他写法，见 [`aliases`]。
    pub fn learn<T: AsRef<[u8]>>(&mut self, texts: impl IntoIterator<Item = T>) {
        #[cfg(unix)]
        if let Some(id) = self.id {
            let mut finder = aliases::Finder::new(id);
            let found = texts.into_iter().flat_map(|t| finder.search(t.as_ref()));
            let found = found.collect();
            self.recognize(found);
        }
        #[cfg(not(unix))]
        let _ = texts;
    }

    /// 从一项缓存里学，见 [`Self::learn`]。要趁源工作区还在原处。
    pub fn learn_from(&mut self, rel: &Path, at: &Path, scan: &TreeScan, cfg: &Relocate) {
        if cfg!(windows) {
            return;
        }
        let mv = self.clone();
        let cache = Cache {
            rel,
            at,
            scan,
            mv: &mv,
        };
        let links = scan.links.iter().filter(|(_, to)| to.is_absolute());
        let links = links.map(|(_, to)| to.to_string_lossy().into_owned().into_bytes());
        let rules = RELOCATORS.iter().filter(|r| r.enabled(cfg));
        let files = rules.flat_map(|rule| rule.tells(&cache));
        self.learn(links.chain(files.filter_map(|file| cache.text(file))));
    }

    /// 替换文本中所有完整出现的源路径；没有变化时返回 `None`。
    pub fn rewrite(&self, text: &[u8]) -> Option<Vec<u8>> {
        // 一次扫描完成：新路径里可能又含有某种旧写法，不能对着改过的内容再改一遍。
        let mut next: Vec<Option<usize>> = Vec::new();
        for (old, _) in &self.pairs {
            next.push(find_path(text, old, 0));
        }
        let mut out = Vec::new();
        let mut copied = 0;
        loop {
            // 同一处有几种写法匹配时，排在前面的更长。
            let first = next
                .iter()
                .enumerate()
                .filter_map(|(i, at)| Some((*at.as_ref()?, i)));
            let Some((at, i)) = first.min() else {
                break;
            };
            let (old, new) = &self.pairs[i];
            out.extend_from_slice(&text[copied..at]);
            out.extend_from_slice(new);
            copied = at + old.len();
            for (at, (old, _)) in next.iter_mut().zip(&self.pairs) {
                if at.is_some_and(|at| at < copied) {
                    *at = find_path(text, old, copied);
                }
            }
        }
        if copied == 0 {
            return None;
        }
        out.extend_from_slice(&text[copied..]);
        Some(out)
    }

    pub fn mentioned_in(&self, text: &[u8]) -> bool {
        self.pairs
            .iter()
            .any(|(old, _)| find_path(text, old, 0).is_some())
    }

    /// 位于源工作区内的绝对路径换算到新工作区。
    pub fn retarget(&self, path: &Path) -> Option<PathBuf> {
        Some(self.to.join(self.within(path)?))
    }

    /// 源工作区内的绝对路径在工作区里的位置。
    fn within<'p>(&self, path: &'p Path) -> Option<&'p Path> {
        self.from.iter().find_map(|r| path.strip_prefix(r).ok())
    }

    /// `file`（相对工作区）里的相对路径 `target` 指到工作区外面时，给出在新位置仍指向同一处的
    /// 写法：两个工作区的深度不同，照搬就会指到别处。不需要改的返回 `None`。
    pub fn reanchor(&self, file: &Path, target: &Path) -> Option<PathBuf> {
        let mut at = self.root.join(file.parent()?);
        let mut rest = target.components().peekable();
        while let Some(part) =
            rest.next_if(|p| matches!(p, Component::ParentDir | Component::CurDir))
        {
            if part == Component::ParentDir {
                at.pop();
            }
        }
        if target.has_root() || at.starts_with(&self.root) {
            return None;
        }
        at.extend(rest);
        // 出去之后又可以回到源工作区里。
        let real = self.retarget(&at).unwrap_or(at);
        let new = relative(&self.to.join(file.parent()?), &real);
        (new != target).then_some(new)
    }

    /// `file`（相对工作区）是一个链接，指向 `target`。需要改时给出它在新位置该指向哪里。
    pub fn relink(&self, file: &Path, target: &Path) -> Option<PathBuf> {
        if target.is_absolute() {
            self.retarget(target)
        } else {
            self.reanchor(file, target)
        }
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
            root: self.root.join(rel),
            from,
            to: PathBuf::new(),
            pairs,
            #[cfg(unix)]
            id: None,
            leaves_behind: false,
        }
    }
}

/// 从目录 `from` 到 `to` 的相对路径；两者不在同一个盘符下时只能用绝对路径。
fn relative(from: &Path, to: &Path) -> PathBuf {
    let shared = from.components().zip(to.components());
    let shared = shared.take_while(|(a, b)| a == b).count();
    if shared == 0 {
        return to.to_path_buf();
    }
    let up = from.components().skip(shared).map(|_| Component::ParentDir);
    let out: PathBuf = up.chain(to.components().skip(shared)).collect();
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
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

/// `at` 处是一个路径的开头，不是更长路径的中间。
/// `file:///a` 里路径前面是 `//`，仍是完整路径；`/x/a` 里的 `/a` 则不是。
fn starts_clean(text: &[u8], at: usize) -> bool {
    match at.checked_sub(1).map(|i| text[i]) {
        None => true,
        Some(b'/') => text[..at].ends_with(b"//"),
        Some(b) => !is_name_byte(b),
    }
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
            let after = text.get(at + path.len()).copied();
            if starts_clean(text, at) && !after.is_some_and(is_name_byte) {
                return Some(at);
            }
        }
        at += 1;
    }
    None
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
    /// 哪些文件里有工具记下的绝对路径，从中可以认出源工作区的其他写法。
    fn tells<'a>(&self, _: &Cache<'a>) -> Vec<&'a PathBuf> {
        Vec::new()
    }
    /// 返回改动的文件数。
    fn run(&self, cache: &Cache) -> Result<usize>;
}

const RELOCATORS: &[&dyn Relocator] = &[
    &Links,
    &venv::PythonVenv,
    &cargo_target::CargoTarget,
    &node_modules::NodeModules,
    &next_build::NextBuild,
    &type_checks::TypeChecks,
];

pub fn relocate(cache: &Cache, cfg: &Relocate) -> Result<usize> {
    let mut changed = 0;
    for rule in RELOCATORS.iter().filter(|r| r.enabled(cfg)) {
        changed += rule.run(cache)?;
    }
    Ok(changed)
}

/// 符号链接与 Windows 目录联接：指向源工作区的一律改到新工作区，指到外面的仍指向原处。
struct Links;

impl Relocator for Links {
    fn enabled(&self, cfg: &Relocate) -> bool {
        cfg.links
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        let mut changed = 0;
        for (rel, target) in &cache.scan.links {
            let Some(new) = cache.mv.relink(&cache.rel.join(rel), target) else {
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
        replace(text, &[old], new)
    }

    fn replace(text: &str, old: &[&str], new: &str) -> Option<String> {
        let mut mv = Move::new(Path::new("/none/a"), Path::new("/none/b"));
        mv.pairs = old.iter().map(|old| ((*old).into(), new.into())).collect();
        let found = mv.rewrite(text.as_bytes());
        found.map(|v| String::from_utf8(v).unwrap())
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

    #[cfg(unix)]
    #[test]
    fn relative_paths_that_leave_the_worktree() {
        let get = |to: &str, file: &str, target: &str| {
            let mv = Move::new(Path::new("/none/r"), Path::new(to));
            let new = mv.reanchor(Path::new(file), Path::new(target));
            new.map(|p| p.to_str().unwrap().to_owned())
        };
        let deep = "/none/r/.claude/worktrees/w";
        let bin = "node_modules/.bin/x";
        assert_eq!(
            get(deep, "node_modules/x", "../../store/x").unwrap(),
            "../../../../../store/x"
        );
        assert_eq!(
            get(deep, bin, "./../../../store").unwrap(),
            "../../../../../../store"
        );
        // 出去之后又回来的，跟着到新工作区里。
        assert_eq!(get(deep, bin, "../../../r/a").unwrap(), "../../a");
        assert_eq!(
            get("/none/w/n", "node_modules/x", "../..").unwrap(),
            "../../.."
        );
        assert_eq!(
            get("/none/store/w", "node_modules/x", "../../store/x").unwrap(),
            "../../x"
        );
        // 深度相同，或者没有离开工作区。
        assert_eq!(get("/none/n", "node_modules/x", "../../store/x"), None);
        for inside in ["../packages/a", "..", ".pnpm/x", "/none/store"] {
            assert_eq!(get(deep, "node_modules/x", inside), None, "{inside}");
        }
    }

    #[test]
    fn new_path_may_contain_old_path() {
        assert_eq!(
            rep("/r/x /r", "/r", "/r/.claude/worktrees/w").unwrap(),
            "/r/.claude/worktrees/w/x /r/.claude/worktrees/w"
        );
        // 换上去的内容里含有另一种写法，也只换一次。
        assert_eq!(
            replace("/long/lnk/x:/r/y /r", &["/long/lnk", "/r"], "/r/w").unwrap(),
            "/r/w/x:/r/w/y /r/w"
        );
    }
}
