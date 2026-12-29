//! 副本：cowwt 做出来的每一份克隆与拷贝都出自这里。
//!
//! 保证：
//! - 不带“已锁定”“只能追加”标志，总能改名、修改和删除；
//! - 保留文件的修改时间与权限，目录的修改时间不作保证；
//! - 中途失败留下的残余总能用 [`super::remove_any`] 删掉；
//! - 文件系统没有写时复制能力时克隆失败，绝不静默退化为字节拷贝。

use super::{imp, remove_any, set_mtime, unique_sibling, FileId, TreeScan};
use crate::sched::{self, Channel};
use anyhow::Result;
use std::io;
use std::path::{Path, PathBuf};

/// 克隆单个文件或符号链接。目标必须不存在。
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    imp::clone_file(src, dst)?;
    unlock(dst)
}

/// 从已打开的普通文件克隆，来源不会因为路径被替换而改变。
pub fn clone_handle(src: &std::fs::File, dst: &Path) -> io::Result<()> {
    imp::clone_handle(src, dst)?;
    unlock(dst)
}

/// 普通字节拷贝。
pub fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        return copy_link(src, dst);
    }
    std::fs::copy(src, dst)?;
    // 带着标志连修改时间都设不了。
    unlock(dst)?;
    set_mtime(dst, meta.modified()?)
}

/// 复制符号链接本身（不跟随）。
pub(super) fn copy_link(src: &Path, dst: &Path) -> io::Result<()> {
    let target = std::fs::read_link(src)?;
    make_link(src, &target, dst)
}

/// 创建与 `like` 同类的链接，指向 `target`。
#[cfg(unix)]
pub(crate) fn make_link(_like: &Path, target: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(windows)]
pub(crate) fn make_link(like: &Path, target: &Path, dst: &Path) -> io::Result<()> {
    imp::make_link(like, target, dst)
}

/// 实测能否把 `sample` 克隆到 `dst_dir`。
pub fn can_clone(sample: &Path, dst_dir: &Path) -> bool {
    let probe = unique_sibling(&dst_dir.join("probe"));
    let ok = clone_file(sample, &probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// 一次系统调用克隆整个目录，平台不支持时返回 `None`。`locked` 是其中带有锁定标志的
/// 条目，相对 `src`。
pub(crate) fn clone_dir<'a>(
    src: &Path,
    dst: &Path,
    locked: impl IntoIterator<Item = &'a Path>,
) -> Option<io::Result<()>> {
    let done = imp::clone_dir(src, dst)?;
    Some(done.and_then(|()| unlock_all(dst, locked)))
}

/// 克隆整棵目录树。`dst` 必须不存在，且位于暂存区：失败时残留由调用方丢弃。
pub fn clone_tree(src: &Path, dst: &Path, scan: &TreeScan) -> Result<()> {
    // 被排除的目录可能很大（例如嵌套的 worktree），此时逐项克隆，不先复制再删除。
    if !scan.skipped_dir {
        let locked = scan.locked.iter().map(PathBuf::as_path);
        if let Some(result) = clone_dir(src, dst, locked) {
            result?;
            for rel in &scan.skipped {
                remove_any(&dst.join(rel))?;
            }
            return Ok(());
        }
    }
    materialize(src, dst, scan, Channel::Metadata, clone_file)
}

/// 普通字节拷贝整棵目录树，仅用于用户显式要求的场景。对 `dst` 的要求同 [`clone_tree`]。
pub fn copy_tree(src: &Path, dst: &Path, scan: &TreeScan) -> Result<()> {
    materialize(src, dst, scan, Channel::Read, copy_file)
}

/// 源目录可能正在被其他进程修改，途中消失的条目直接忽略。
fn ignore_missing(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn materialize(
    src: &Path,
    dst: &Path,
    scan: &TreeScan,
    channel: Channel,
    place: fn(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    std::fs::create_dir(dst)?;
    for rel in &scan.dirs {
        std::fs::create_dir(dst.join(rel))?;
    }
    sched::each(channel, scan.files.iter().collect(), |rel| {
        Ok(ignore_missing(place(&src.join(rel), &dst.join(rel)))?)
    })?;
    for (rel, target) in &scan.links {
        ignore_missing(make_link(&src.join(rel), target, &dst.join(rel)))?;
    }
    // 目录属性最后设置，且子目录先于父目录，避免只读目录挡住写入或 mtime 被改掉。
    let dirs = scan.dirs.iter().rev().map(PathBuf::as_path);
    for rel in dirs.chain([Path::new("")]) {
        ignore_missing(copy_dir_attrs(&src.join(rel), &dst.join(rel)))?;
    }
    Ok(())
}

pub(crate) fn copy_dir_attrs(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(src)?;
    set_mtime(dst, meta.modified()?)?;
    #[cfg(unix)]
    std::fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}

/// 带有“已锁定”或“只能追加”标志。只有 macOS 有这类标志；克隆会把它们一并带过来，
/// 带着它们的文件、目录与链接以后改不了也删不掉。
pub(crate) fn is_locked(id: &FileId) -> bool {
    #[cfg(target_os = "macos")]
    return id.flags & super::meta::LOCKED != 0;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        false
    }
}

/// 上级目录在前：锁定的目录里什么都改不了。
fn unlock_all<'a>(dst: &Path, locked: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
    for rel in [Path::new("")].into_iter().chain(locked) {
        ignore_missing(unlock(&dst.join(rel)))?;
    }
    Ok(())
}

/// 去掉自己刚做出来的副本上的锁定标志，不跟随链接。
fn unlock(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return super::meta::unlock(path, &path.symlink_metadata()?);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::scan;
    use std::time::{Duration, SystemTime};

    /// 几天前写好的只读文件。
    fn old_file(path: &Path) -> SystemTime {
        std::fs::write(path, "x").unwrap();
        let at = SystemTime::now() - Duration::from_secs(400_000);
        set_mtime(path, at).unwrap();
        let mut permissions = path.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(path, permissions).unwrap();
        path.metadata().unwrap().modified().unwrap()
    }

    fn check(copy: &Path, at: SystemTime) {
        let meta = copy.symlink_metadata().unwrap();
        assert_eq!(meta.modified().unwrap(), at, "{}", copy.display());
        assert!(meta.permissions().readonly(), "{}", copy.display());
        assert_eq!(std::fs::read(copy).unwrap(), b"x");
    }

    fn whole(root: &Path) -> TreeScan {
        scan(root, &|_| false)
            .unwrap()
            .complete(|_, _| true)
            .unwrap()
    }

    #[test]
    fn copies_keep_times_and_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("inner")).unwrap();
        let at = old_file(&src.join("inner/file"));
        copy_file(&src.join("inner/file"), &tmp.path().join("copy")).unwrap();
        check(&tmp.path().join("copy"), at);
        copy_tree(&src, &tmp.path().join("tree"), &whole(&src)).unwrap();
        check(&tmp.path().join("tree/inner/file"), at);
        if can_clone(&src.join("inner/file"), tmp.path()) {
            clone_file(&src.join("inner/file"), &tmp.path().join("clone")).unwrap();
            check(&tmp.path().join("clone"), at);
            clone_tree(&src, &tmp.path().join("cloned"), &whole(&src)).unwrap();
            check(&tmp.path().join("cloned/inner/file"), at);
        }
    }

    #[test]
    fn what_a_failure_leaves_behind_can_be_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        old_file(&src.join("a/b/file"));
        let mut listed = whole(&src);
        // 清单里的上级目录对不上，做到一半就会失败。
        listed.dirs.push(PathBuf::from("no/such"));
        assert!(copy_tree(&src, &dst, &listed).is_err());
        assert!(dst.exists());
        remove_any(&dst).unwrap();
        assert!(!dst.exists());
    }

    #[cfg(target_os = "macos")]
    mod locked {
        use super::*;

        fn flag(how: &str, paths: &[PathBuf]) {
            let done = std::process::Command::new("/usr/bin/chflags")
                .args(["-h", how])
                .args(paths)
                .status()
                .unwrap();
            assert!(done.success());
        }

        #[test]
        fn copies_are_never_locked() {
            for how in ["uchg", "uappnd"] {
                let tmp = tempfile::tempdir().unwrap();
                let at = |name: &str| tmp.path().join(name);
                let src = at("src");
                std::fs::create_dir_all(src.join("inner")).unwrap();
                let file = src.join("inner/file");
                std::fs::write(&file, "x").unwrap();
                std::os::unix::fs::symlink("file", src.join("inner/link")).unwrap();
                let locked = [
                    file.clone(),
                    src.join("inner/link"),
                    src.join("inner"),
                    src.clone(),
                ];
                flag(how, &locked);
                let listed = whole(&src);
                assert_eq!(listed.locked.len(), 3);
                let results = [
                    copy_file(&file, &at("copy")).map_err(Into::into),
                    copy_tree(&src, &at("copied"), &listed),
                    clone_file(&file, &at("clone")).map_err(Into::into),
                    clone_file(&src.join("inner/link"), &at("link")).map_err(Into::into),
                    std::fs::File::open(&file)
                        .and_then(|f| clone_handle(&f, &at("handle")))
                        .map_err(Into::into),
                    clone_tree(&src, &at("cloned"), &listed),
                ];
                flag(&format!("no{how}"), &locked[1..]);
                flag(&format!("no{how}"), &locked[..1]);
                for (i, r) in results.into_iter().enumerate() {
                    r.unwrap_or_else(|e| panic!("{how} {i}: {e:#}"));
                }
                let copies = [
                    "copy",
                    "copied",
                    "copied/inner",
                    "copied/inner/file",
                    "clone",
                    "link",
                    "handle",
                    "cloned",
                    "cloned/inner",
                    "cloned/inner/file",
                    "cloned/inner/link",
                ];
                for name in copies {
                    assert!(!is_locked(&FileId::read(&at(name)).unwrap()), "{name}");
                }
                std::fs::write(at("cloned/inner/file"), "changed").unwrap();
            }
        }
    }
}
