//! 缓存里取决于仓库文件、锁文件却没有记下的内容。
//!
//! - 项目用 `*.patch` 改写依赖（patch-package）；
//! - Prisma 按 schema 把客户端生成在 `node_modules` 里；
//! - 从本地目录复制安装的 Python 包，以及要用到仓库里编译结果的可编辑安装。
//!
//! 锁文件相同时它们仍然可能来自另一个分支，所以单独核对，确认不了的不带入。

use super::source::Listing;
use crate::facts::installed::is_modules;
use crate::fs::{FileId, TreeScan};
use crate::git::cmd::capture;
use crate::git::index::HashKind;
use crate::git::tracked::local_path;
use crate::git::Repo;
use cowwt_decide::Time;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

const PATCH: &str = "patch";
const SCHEMA: &str = "prisma";
/// Prisma 把生成客户端时用的 schema 原样放在旁边。
const SCHEMA_COPY: &str = "schema.prisma";
const PRISMA_DIR: &str = ".prisma/client";
/// 客户端生成在自选的目录里时，运行时也复制在旁边；包自带的 schema 旁边没有。
const PRISMA_RUNTIME: &str = "runtime";
/// Python 包从哪里装来。
const ORIGIN: &str = "direct_url.json";
/// meson-python 可编辑安装的加载代码。
const MESON_LOADER: &str = "_editable_loader.py";
/// 编译好的 Python 扩展模块。
const MODULES: [&str; 2] = ["so", "pyd"];
const ACTIVATION: &str = "bin/activate";
/// 通常用来放补丁的目录。
const PATCH_DIR: &str = "patches";

fn has_extension(path: &Path, wanted: &str) -> bool {
    path.extension() == Some(OsStr::new(wanted))
}

/// 内容会影响依赖的文件。
pub(super) fn is_input(path: &Path) -> bool {
    has_extension(path, PATCH) || has_extension(path, SCHEMA)
}

/// 一个来源里的这些文件，与目标提交比较。
pub(crate) struct Inputs<'a> {
    pub repo: &'a Repo,
    pub root: &'a Path,
    /// 来源私有的 git 目录；热基线为 `None`，它的缓存在建立时就与自己的提交核对过。
    pub git_dir: Option<&'a Path>,
    pub target: &'a str,
    pub listing: &'a Listing,
    /// 见 [`Self::newest_patch`]。
    patches: OnceLock<Option<Time>>,
    /// 从某个提交到目标，有没有删掉补丁。
    removed: Mutex<HashMap<String, bool>>,
}

impl<'a> Inputs<'a> {
    pub fn new(
        repo: &'a Repo,
        root: &'a Path,
        git_dir: Option<&'a Path>,
        target: &'a str,
        listing: &'a Listing,
    ) -> Self {
        Self {
            repo,
            root,
            git_dir,
            target,
            listing,
            patches: OnceLock::new(),
            removed: Mutex::default(),
        }
    }

    /// 缓存 `rel` 里的这类内容与目标一致。`since` 是它装完或带入的时刻，较晚的那个。
    pub fn agree(&self, rel: &str, scan: &TreeScan, since: Option<Time>) -> bool {
        let at = self.root.join(rel);
        if !is_modules(rel) {
            return self.environment_agrees(&at, scan);
        }
        self.schemas_agree(&at, scan) && self.patches_agree(since)
    }

    /// Python 虚拟环境里没有只在来源里才对的内容。
    fn environment_agrees(&self, at: &Path, scan: &TreeScan) -> bool {
        let mut is_editable = false;
        for file in &scan.files {
            match origin(at, file) {
                Some(dir) if !dir.editable => return false,
                Some(_) => is_editable = true,
                None => {}
            }
            let name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
            // meson-python 每次导入都回到仓库里的构建目录，它不会一起带过去。
            if name.ends_with(MESON_LOADER) || (is_activation(file) && is_foreign(at, file)) {
                return false;
            }
        }
        // 编译好的扩展模块放在源码旁边，同样不会带过去。
        let mut left = self.listing.unknown().iter();
        !is_editable || !left.any(|u| !u.is_dir && MODULES.iter().any(|m| has_extension(&u.rel, m)))
    }

    /// 索引里以 `extension` 结尾的文件与序号。
    fn tracked<'s>(&'s self, extension: &'s str) -> impl Iterator<Item = (PathBuf, usize)> + 's {
        let entries = self.listing.index().entries.iter().enumerate();
        entries
            .filter(|(_, entry)| entry.path.ends_with(extension.as_bytes()))
            .map(|(i, entry)| (local_path(&entry.path), i))
            .filter(|(path, _)| has_extension(path, extension))
    }

    fn schemas_agree(&self, at: &Path, scan: &TreeScan) -> bool {
        let mut used = generated(scan).peekable();
        if used.peek().is_none() {
            return true;
        }
        let Some(differing) = self.listing.differing() else {
            return false;
        };
        let differing: HashSet<&PathBuf> = differing.iter().collect();
        let wanted: HashSet<&[u8]> = self
            .tracked(SCHEMA)
            .filter(|(path, _)| !differing.contains(path))
            .map(|(_, i)| self.listing.index().oid(i))
            .collect();
        used.all(|file| {
            let ids = std::fs::read(at.join(file)).map(|text| ids(&text, self.repo.hash));
            ids.is_ok_and(|ids| ids.iter().any(|id| wanted.contains(id.as_slice())))
        })
    }

    /// 装依赖时用的补丁就是目标提交里的那些。
    fn patches_agree(&self, since: Option<Time>) -> bool {
        let is_same = self
            .listing
            .differing()
            .is_some_and(|paths| !paths.iter().any(|p| has_extension(p, PATCH)));
        let Some(git_dir) = self.git_dir else {
            return is_same;
        };
        let newest = is_same.then(|| *self.patches.get_or_init(|| self.newest_patch()));
        let (Some(newest), Some(since)) = (newest.flatten(), since) else {
            return false;
        };
        // 装完之后才换上的不算；换分支时删掉的，磁盘上已经看不出来。
        newest <= since
            && !before(git_dir, since)
                .iter()
                .any(|old| self.is_removed(old))
    }

    /// 磁盘上的补丁正是索引里的那些时，其中最近的修改时间，包括 [`PATCH_DIR`] 自己的。
    fn newest_patch(&self) -> Option<Time> {
        let is_stray = |rel: &Path, is_dir: bool| match is_dir {
            true => rel.file_name() == Some(OsStr::new(PATCH_DIR)),
            false => has_extension(rel, PATCH),
        };
        let mut unknown = self.listing.unknown().iter();
        if unknown.any(|u| is_stray(&u.rel, u.is_dir)) {
            return None;
        }
        let index = self.listing.index();
        let mut newest = cowwt_decide::EARLIEST;
        for (rel, i) in self.tracked(PATCH) {
            let at = self.root.join(&rel);
            // 稀疏检出没有写出它，装依赖时也就用不上。
            if index.entries[i].is_skipped() && at.symlink_metadata().is_err() {
                continue;
            }
            let id = FileId::read(&at).ok().filter(FileId::is_file)?;
            let ids = ids(&std::fs::read(&at).ok()?, self.repo.hash);
            if !ids.iter().any(|id| id == index.oid(i)) {
                return None;
            }
            newest = newest.max(id.mtime);
            // 别的目录里随时有不相干的文件增减。
            let is_own = |dir: &&Path| dir.file_name() == Some(OsStr::new(PATCH_DIR));
            if let Some(dir) = rel.parent().filter(is_own) {
                newest = newest.max(FileId::read(&self.root.join(dir)).ok()?.mtime);
            }
        }
        Some(newest)
    }

    /// 从提交 `old` 到目标删掉了补丁。比较不了的算删掉了。
    fn is_removed(&self, old: &str) -> bool {
        if old == self.target {
            return false;
        }
        let mut known = self.removed.lock().unwrap_or_else(PoisonError::into_inner);
        *known.entry(old.to_owned()).or_insert_with(|| {
            let mut ask = self.repo.git_cmd();
            ask.args(["diff-tree", "-r", "--name-only", "--no-renames"])
                .args(["--diff-filter=D", old, self.target, "--", "*.patch"]);
            capture(&mut ask).map_or(true, |found| !found.is_empty())
        })
    }
}

/// 生成 Prisma 客户端时用的 schema 的副本。
fn generated(scan: &TreeScan) -> impl Iterator<Item = &PathBuf> {
    scan.files.iter().filter(|file| {
        let Some(dir) = file.parent() else {
            return false;
        };
        file.file_name() == Some(OsStr::new(SCHEMA_COPY))
            && (dir.ends_with(PRISMA_DIR) || scan.dirs.contains(&dir.join(PRISMA_RUNTIME)))
    })
}

/// Python 包来自哪个本地目录。可编辑安装只指向那个目录，否则是复制来的。
#[derive(Deserialize)]
struct LocalDir {
    #[serde(default)]
    editable: bool,
}

/// `file` 说明所在的 Python 包来自本地目录时，给出其中的内容。
fn origin(at: &Path, file: &Path) -> Option<LocalDir> {
    #[derive(Deserialize)]
    struct Origin {
        dir_info: Option<LocalDir>,
    }
    if file.file_name() != Some(OsStr::new(ORIGIN)) {
        return None;
    }
    let text = std::fs::read(at.join(file)).ok()?;
    serde_json::from_slice::<Origin>(&text).ok()?.dir_info
}

fn is_activation(file: &Path) -> bool {
    file.ends_with(ACTIVATION)
}

/// 激活脚本指向的是别的虚拟环境：整个项目移动过，或者是照搬来的，改正路径也认不出它。
fn is_foreign(at: &Path, file: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(at.join(file)) else {
        return true;
    };
    let own = file.parent().and_then(Path::parent).map(|dir| at.join(dir));
    let own = own.and_then(|dir| dir.canonicalize().ok());
    let mut named = text.lines().filter_map(|line| {
        let line = line.trim_start().trim_start_matches("export ");
        let value = line.strip_prefix("VIRTUAL_ENV=")?.trim_end();
        let value = value.trim_matches(['"', '\'']);
        value.starts_with('/').then_some(value)
    });
    // 不去看网络卷：服务器没有响应时会一直等待。
    let slow = crate::fs::slow_mounts();
    named.any(|dir| {
        let is_slow = slow.iter().any(|at| Path::new(dir).starts_with(at));
        is_slow || Path::new(dir).canonicalize().ok() != own
    })
}

/// 内容编号。git 检出时可能转换换行，所以统一为 LF 再算一次。
fn ids(content: &[u8], hash: HashKind) -> [Vec<u8>; 2] {
    let plain: Vec<u8> = content
        .iter()
        .enumerate()
        .filter(|(i, b)| **b != b'\r' || content.get(i + 1) != Some(&b'\n'))
        .map(|(_, b)| *b)
        .collect();
    [
        hash.object_id("blob", content),
        hash.object_id("blob", &plain),
    ]
}

/// `since` 那一刻可能所在的提交，此后没有切换过提交时为空。没有记录切换过程的仓库里无从得知。
fn before(git_dir: &Path, since: Time) -> Vec<String> {
    let log = std::fs::read(git_dir.join("logs/HEAD")).unwrap_or_default();
    left_since(&String::from_utf8_lossy(&log), since)
}

/// 每一行是 `旧 新 名字 <邮箱> 秒 时区\t说明`，从早到晚。
fn left_since(log: &str, since: Time) -> Vec<String> {
    let since = since.div_euclid(1_000_000_000);
    let mut out = Vec::new();
    for line in log.lines() {
        let about = line.split('\t').next().unwrap_or_default();
        let mut commits = about.splitn(3, ' ');
        let (old, new) = (commits.next(), commits.next());
        let at = about.rsplit(' ').nth(1).and_then(|at| at.parse().ok());
        let (Some(old), Some(new), Some(at)) = (old, new, at) else {
            continue;
        };
        let at: Time = at;
        if at < since {
            continue;
        }
        // 刚建立时没有“之前”。
        let is_first = old.bytes().all(|b| b == b'0');
        out.push(if is_first { new } else { old }.to_owned());
        // 只精确到秒：同一秒里的分不清先后，都算。
        if at > since {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_that_were_left_after_a_moment() {
        let line = |old: &str, new: &str, at: u32| {
            format!("{old} {new} A B <a@b> {at} +0800\tcheckout: moving from x to y 5 6\n")
        };
        let log = line("00", "a", 100) + &line("a", "b", 200) + &line("b", "c", 200);
        let log = log + "broken\n" + &line("c", "d", 300) + &line("d", "e", 400);
        let get = |at: Time| left_since(&log, at * 1_000_000_000 + 5).join(" ");
        assert_eq!(get(99), "a");
        assert_eq!(get(150), "a");
        assert_eq!(get(200), "a b c");
        assert_eq!(get(300), "c d");
        assert_eq!(get(400), "d");
        assert_eq!(get(401), "");
    }

    #[test]
    fn python_packages_copied_from_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let is = |name: &str, text: &str| {
            std::fs::write(tmp.path().join(name), text).unwrap();
            origin(tmp.path(), Path::new(name)).is_some_and(|dir| !dir.editable)
        };
        assert!(is(ORIGIN, r#"{"url": "file:///x", "dir_info": {}}"#));
        assert!(!is(
            ORIGIN,
            r#"{"url": "file:///x", "dir_info": {"editable": true}}"#
        ));
        assert!(!is(ORIGIN, r#"{"url": "https://x", "vcs_info": {}}"#));
        assert!(!is("other.json", r#"{"url": "file:///x", "dir_info": {}}"#));
    }

    #[test]
    fn schemas_that_came_with_a_package_do_not_count() {
        let paths = |all: &[&str]| all.iter().map(PathBuf::from).collect();
        let scan = TreeScan {
            files: paths(&[
                ".prisma/client/schema.prisma",
                "@x/client/schema.prisma",
                "adapter/schema.prisma",
            ]),
            dirs: paths(&["@x/client/runtime"]),
            ..TreeScan::default()
        };
        assert_eq!(generated(&scan).count(), 2);
    }
}
