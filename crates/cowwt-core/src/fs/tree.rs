//! 目录树级别的扫描。
//!
//! 结果分成列出的条目与缺口两部分，调用方必须说明怎样对待缺口才拿得到条目，见 [`Scanned`]。

use super::{bulk, replica::is_locked, FileId, Kind};
use crate::sched::{self, Channel};
use anyhow::Result;
use cowwt_git_shim::lang::pick;
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// 没能列出的内容：路径相对扫描根，以及原因。
#[derive(Debug)]
pub struct Gap {
    pub rel: PathBuf,
    pub why: Why,
}

#[derive(Debug)]
pub enum Why {
    /// 目录读不了：没有权限、路径过长等。
    Unreadable(io::Error),
    /// 那里挂载着另一个卷。
    OtherVolume,
    /// 套接字、管道、设备等。
    Special,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Unreadable(e) => e.fmt(f),
            Self::OtherVolume => f.write_str(pick("在另一个卷上", "it is on another volume")),
            Self::Special => f.write_str(pick(
                "不是普通文件、目录或链接",
                "it is not a regular file, directory or link",
            )),
        }
    }
}

impl fmt::Display for Gap {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.rel.as_os_str().is_empty() {
            return self.why.fmt(f);
        }
        write!(f, "{}: {}", self.rel.display(), self.why)
    }
}

/// 扫描的结果。选定怎样对待缺口之后才能取出列出的内容。
#[must_use]
#[derive(Debug)]
pub struct Scanned<T> {
    found: T,
    gaps: Vec<Gap>,
}

impl<T> Scanned<T> {
    pub(crate) fn new(found: T, gaps: Vec<Gap>) -> Self {
        Self { found, gaps }
    }

    /// 要的是完整的清单：有 `matters` 认为要紧的缺口就整个失败。
    pub fn complete(self, matters: impl Fn(&T, &Gap) -> bool) -> Result<T, Gap> {
        match self.gaps.into_iter().find(|g| matters(&self.found, g)) {
            Some(gap) => Err(gap),
            None => Ok(self.found),
        }
    }

    /// 套接字、管道等只跳过它自己；其余缺口让整个目录不能用，不留下残缺的内容。
    pub fn sound(self) -> Result<T, Gap> {
        let real = |gap: &Gap| !matches!(gap.why, Why::Special);
        match self.gaps.into_iter().find(real) {
            Some(gap) => Err(gap),
            None => Ok(self.found),
        }
    }

    /// 跳过缺口，并交给调用方列出或用别的办法补上。
    pub fn partial(self) -> (T, Vec<Gap>) {
        (self.found, self.gaps)
    }
}

/// 目录树清单，路径均相对扫描根；`dirs` 保证父目录在前。
#[derive(Debug, Default)]
pub struct TreeScan {
    pub dirs: Vec<PathBuf>,
    /// 与 `dirs` 一一对应的修改时间，纳秒。
    pub dir_times: Vec<i64>,
    pub files: Vec<PathBuf>,
    /// 与 `files` 一一对应。
    pub ids: Vec<FileId>,
    /// 与 `files` 一一对应的数据流标识，见 [`bulk::Found::stream`]。
    pub streams: Vec<Option<u64>>,
    pub links: Vec<(PathBuf, PathBuf)>,
    /// 被排除规则命中的条目，以及套接字、管道等特殊文件。
    pub skipped: Vec<PathBuf>,
    /// `skipped` 中是否含有目录。
    pub skipped_dir: bool,
    /// 带有锁定标志的文件、目录与链接，上级目录在前。
    pub locked: Vec<PathBuf>,
}

impl TreeScan {
    fn absorb(&mut self, other: Self) {
        self.dirs.extend(other.dirs);
        self.dir_times.extend(other.dir_times);
        self.files.extend(other.files);
        self.ids.extend(other.ids);
        self.streams.extend(other.streams);
        self.links.extend(other.links);
        self.skipped.extend(other.skipped);
        self.skipped_dir |= other.skipped_dir;
        self.locked.extend(other.locked);
    }

    /// 去掉 `roots` 中各目录及其下的全部条目。
    pub fn without(&mut self, roots: &HashSet<PathBuf>) {
        let kept = |rel: &Path| !roots.iter().any(|root| rel.starts_with(root));
        fn pick<T>(items: &mut Vec<T>, keep: &[bool]) {
            let mut at = keep.iter();
            items.retain(|_| *at.next().unwrap_or(&true));
        }
        let keep: Vec<bool> = self.files.iter().map(|rel| kept(rel)).collect();
        pick(&mut self.files, &keep);
        pick(&mut self.ids, &keep);
        pick(&mut self.streams, &keep);
        let keep: Vec<bool> = self.dirs.iter().map(|rel| kept(rel)).collect();
        pick(&mut self.dirs, &keep);
        pick(&mut self.dir_times, &keep);
        self.links.retain(|(rel, _)| kept(rel));
        self.skipped.retain(|rel| kept(rel));
        self.locked.retain(|rel| kept(rel));
    }

    /// 普通文件与链接的数量。
    pub fn count(&self) -> u64 {
        (self.files.len() + self.links.len()) as u64
    }
}

/// 一个目录里的条目在不在 `dev` 这个卷上。挂载点在 macOS 上显示为被盖住的那个目录，进去
/// 之后里面的条目才属于另一个卷；在 Linux 上它自己就显示为另一个卷。只看目录：叠加
/// 文件系统上，文件与目录报告的设备编号本来就可能不同。
pub(crate) fn is_elsewhere(id: &FileId, dev: u64) -> bool {
    id.dev != dev && (id.kind == Kind::Dir || cfg!(target_os = "macos"))
}

/// 扫描 `root`。`skip` 接收相对路径，返回 true 表示排除（目录则整棵排除）。
/// 只有 `root` 自己读不了时才返回错误。
pub fn scan(root: &Path, skip: &(dyn Fn(&Path) -> bool + Sync)) -> Result<Scanned<TreeScan>> {
    let dev = FileId::read(root)?.dev;
    let parts = sched::walk(Channel::Read, vec![PathBuf::new()], |rel, more| {
        let (mut out, mut gaps) = (TreeScan::default(), Vec::new());
        let entries = match bulk::read_dir(&root.join(&rel)) {
            Ok(entries) => entries,
            Err(e) if rel.as_os_str().is_empty() => return Err(e.into()),
            // 来源可能正在被其他进程修改，途中消失的条目直接忽略。
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((out, gaps)),
            Err(e) => {
                gaps.push(Gap {
                    rel,
                    why: Why::Unreadable(e),
                });
                return Ok((out, gaps));
            }
        };
        let whole = !rel.as_os_str().is_empty()
            && !entries.is_empty()
            && entries.iter().all(|e| is_elsewhere(&e.id, dev));
        if whole {
            gaps.push(Gap {
                rel,
                why: Why::OtherVolume,
            });
            return Ok((out, gaps));
        }
        for entry in entries {
            let child = rel.join(&entry.name);
            let is_dir = entry.id.kind == Kind::Dir;
            if skip(&child) {
                out.skipped_dir |= is_dir;
                out.skipped.push(child);
                continue;
            }
            if is_elsewhere(&entry.id, dev) {
                gaps.push(Gap {
                    rel: child,
                    why: Why::OtherVolume,
                });
                continue;
            }
            if is_locked(&entry.id) {
                out.locked.push(child.clone());
            }
            match entry.id.kind {
                Kind::Symlink => {
                    if let Ok(target) = std::fs::read_link(root.join(&child)) {
                        out.links.push((child, target));
                    }
                }
                Kind::Dir => {
                    out.dirs.push(child.clone());
                    out.dir_times.push(entry.id.mtime);
                    more.push(child);
                }
                Kind::File { .. } => {
                    out.files.push(child);
                    out.ids.push(entry.id);
                    out.streams.push(entry.stream);
                }
                Kind::Other => {
                    out.skipped.push(child.clone());
                    gaps.push(Gap {
                        rel: child,
                        why: Why::Special,
                    });
                }
            }
        }
        Ok((out, gaps))
    })?;
    let (mut all, mut gaps) = (TreeScan::default(), Vec::new());
    for (part, missed) in parts {
        all.absorb(part);
        gaps.extend(missed);
    }
    // 按字节排序时，父目录是子目录的前缀，总在前面。
    let mut dirs: Vec<(PathBuf, i64)> = all.dirs.into_iter().zip(all.dir_times).collect();
    dirs.sort_unstable_by(|a, b| a.0.as_os_str().cmp(b.0.as_os_str()));
    (all.dirs, all.dir_times) = dirs.into_iter().unzip();
    all.locked
        .sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    gaps.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    Ok(Scanned::new(all, gaps))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn callers_choose_what_a_gap_means() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/file"), "x").unwrap();
        let _socket = UnixListener::bind(root.join("a/s")).unwrap();
        let look = || scan(root, &|_| false).unwrap();

        assert!(matches!(
            look().complete(|_, _| true).unwrap_err().why,
            Why::Special
        ));
        assert_eq!(look().sound().unwrap().files, [Path::new("a/file")]);

        let shut = root.join("a/b");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o0)).unwrap();
        if std::fs::read_dir(&shut).is_err() {
            let gap = look().sound().unwrap_err();
            assert_eq!(gap.rel, Path::new("a/b"));
            assert!(matches!(gap.why, Why::Unreadable(_)));
            let (found, gaps) = look().partial();
            assert_eq!((found.count(), gaps.len()), (1, 2));
        }
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(scan(&root.join("none"), &|_| false).is_err());
    }
}
