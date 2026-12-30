//! 源工作区的其他写法。
//!
//! 经过链接进入项目，或输入的大小写与磁盘上的不同，工具记下的就是那一种写法。认不出来，新工作区
//! 就会继续使用源工作区里的内容。这里从工具写下的文本里找出指向同一个目录的路径。

use std::path::PathBuf;

/// 更长的行不是给人看的配置，里面的路径也不会由工具按位置写入。
const MAX_LINE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    Missing,
    Other,
    Root,
}

/// 在一批文本里查找。相同的路径只看一次磁盘。
pub(super) struct Finder {
    /// 源工作区根目录所在的设备与编号。
    root: (u64, u64),
    known: std::collections::HashMap<PathBuf, Place>,
    /// 网络卷与自动挂载点。去看它们可能要等很久。
    slow: Vec<PathBuf>,
}

impl Finder {
    pub fn new(root: (u64, u64)) -> Self {
        Self {
            root,
            known: Default::default(),
            slow: crate::fs::slow_mounts(),
        }
    }

    fn look(&mut self, path: &[u8]) -> Place {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
        if let Some(place) = self.known.get(path) {
            return *place;
        }
        let place = if self.slow.iter().any(|at| path.starts_with(at)) {
            Place::Missing
        } else {
            match std::fs::metadata(path) {
                Ok(meta) if (meta.dev(), meta.ino()) == self.root => Place::Root,
                Ok(_) => Place::Other,
                Err(_) => Place::Missing,
            }
        };
        self.known.insert(path.to_path_buf(), place);
        place
    }

    /// `text` 里指向源工作区根目录的全部写法。
    pub fn search(&mut self, text: &[u8]) -> Vec<PathBuf> {
        let lines = text.split(|&b| b == b'\n');
        lines
            .filter(|line| line.len() <= MAX_LINE)
            .flat_map(|line| self.in_line(line))
            .collect()
    }

    fn in_line(&mut self, line: &[u8]) -> Vec<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let mut out = Vec::new();
        for start in 0..line.len() {
            let is_absolute = line[start] == b'/'
                && line.get(start + 1).is_some_and(|b| *b != b'/')
                && super::starts_clean(line, start);
            if !is_absolute {
                continue;
            }
            for end in start + 2..=line.len() {
                let next = line.get(end).copied();
                if next.is_some_and(super::is_name_byte) {
                    continue;
                }
                let place = self.look(&line[start..end]);
                if place == Place::Root {
                    out.push(PathBuf::from(std::ffi::OsStr::from_bytes(
                        &line[start..end],
                    )));
                }
                // 名字里可以有空格，所以只在上级目录不存在时才确定到此为止。
                let is_over = next == Some(b'/') && place == Place::Missing;
                if place == Place::Root || is_over || next.is_none_or(|b| b"\"':;".contains(&b)) {
                    break;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn finds_every_spelling_of_the_same_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let root = top.join("my repo");
        std::fs::create_dir_all(root.join(".venv/bin")).unwrap();
        std::fs::create_dir(top.join("other")).unwrap();
        std::os::unix::fs::symlink(&root, top.join("lnk")).unwrap();
        let meta = root.metadata().unwrap();
        let mut finder = Finder::new((meta.dev(), meta.ino()));
        let at = |name: &str| top.join(name);
        let lnk = at("lnk").display().to_string();
        for text in [
            format!("#!{lnk}/.venv/bin/python3 -E\nprint('/')\n"),
            format!("VIRTUAL_ENV=\"{lnk}/.venv\""),
            format!("command = /usr/bin/python3 -m venv {lnk}/.venv"),
            format!("{{\"url\": \"file://{lnk}\"}}"),
            lnk.clone(),
        ] {
            assert_eq!(finder.search(text.as_bytes()), [at("lnk")], "{text}");
        }
        let spaced = format!("home = {}/.venv", root.display());
        assert_eq!(finder.search(spaced.as_bytes()), [root]);
        let other = format!("{0}/other/x:{0}/lnk2 https://a.b/c", top.display());
        assert!(finder.search(other.as_bytes()).is_empty());
    }
}
