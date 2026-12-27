//! 跨平台写时复制引擎。
//!
//! 能力以真实探测为准：不根据文件系统名字猜测，而是试着克隆一个文件。
//!
//! 删除、改名与克隆的原语只在这一层以及 `txn`、`share` 内部使用，
//! 其他模块由 clippy 的 `disallowed-methods` 挡住。
#![allow(clippy::disallowed_methods)]

mod anchor;
pub mod bulk;
mod extent;
#[cfg(target_os = "macos")]
pub mod holders;
mod id;
#[cfg(target_os = "macos")]
pub mod meta;
mod rename;
mod stat;
mod tree;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows.rs"]
mod imp;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[path = "unsupported.rs"]
mod imp;

pub mod overlay;

#[cfg(windows)]
pub use imp::share_range;

pub use anchor::Anchor;
pub use extent::{extents, first_extent};
pub use id::FileId;
pub use rename::installs_exclusively;
pub use rename::rename_new;
#[cfg(target_os = "macos")]
pub use rename::swap;
pub use stat::{Kind, Stat};
pub(crate) use tree::copy_dir_attrs;
pub use tree::{clone_tree, copy_tree, scan_readable, scan_tree, TreeScan};

use cowwt_git_shim::lang::pick;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 以写时复制方式克隆单个文件或符号链接，保留 mtime 与权限。
///
/// 目标必须不存在。文件系统不支持时返回错误，绝不静默退化为字节拷贝。
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    imp::clone_file(src, dst)
}

/// 从已打开的普通文件克隆，来源不会因为路径被替换而改变。
pub fn clone_handle(src: &std::fs::File, dst: &Path) -> io::Result<()> {
    imp::clone_handle(src, dst)
}

/// 打开普通文件读取；最后一级是链接时失败，不会读到别处。
pub fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::os::windows::fs::OpenOptionsExt::custom_flags(
            &mut options,
            FILE_FLAG_OPEN_REPARSE_POINT,
        );
    }
    options.open(path)
}

/// 整个目录一次系统调用克隆。平台不支持时返回 `None`。
pub(crate) fn clone_dir_native(src: &Path, dst: &Path) -> Option<io::Result<()>> {
    imp::clone_dir(src, dst)
}

/// 当前平台使用的克隆机制名称。
pub fn mechanism() -> &'static str {
    imp::MECHANISM
}

/// `path` 所在卷的文件系统名称，仅用于展示。
pub fn filesystem_name(path: &Path) -> String {
    imp::filesystem_name(path).unwrap_or_else(|| pick("未知", "unknown").into())
}

/// 实测能否把 `sample` 克隆到 `dst_dir`。
pub fn can_clone(sample: &Path, dst_dir: &Path) -> bool {
    let probe = unique_sibling(&dst_dir.join("probe"));
    let ok = clone_file(sample, &probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// 在同一目录里生成不会冲突的临时文件名。
pub fn unique_sibling(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        ".cowwt-{}-{nanos}-{}-{name}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// 普通字节拷贝，保留 mtime 与权限。
pub fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        return copy_link(src, dst);
    }
    std::fs::copy(src, dst)?;
    // 系统的拷贝会把锁定标志一并带过来，带着它连修改时间都设不了。
    unlock(dst)?;
    if let Ok(mtime) = meta.modified() {
        set_mtime(dst, mtime)?;
    }
    Ok(())
}

/// 复制符号链接本身（不跟随）。
pub(crate) fn copy_link(src: &Path, dst: &Path) -> io::Result<()> {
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

/// `root` 里通往某个条目的各级上级目录，不跟随链接。
#[derive(Debug, PartialEq, Eq)]
pub enum Parents {
    /// 全都是真正的目录。
    Real,
    /// 从这一级（相对 `root`）起不存在，它上面的都是真正的目录。
    Missing(PathBuf),
    /// 其中有一级是链接或文件：按路径走下去会到别处，或者根本走不通。
    Blocked,
}

pub fn parents(root: &Path, rel: &Path) -> Parents {
    let mut above: Vec<&Path> = rel.ancestors().skip(1).collect();
    above.pop(); // `root` 自己
    for dir in above.into_iter().rev() {
        match root.join(dir).symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Parents::Missing(dir.to_path_buf());
            }
            _ => return Parents::Blocked,
        }
    }
    Parents::Real
}

/// 设置 mtime；只读文件需要先临时放开写权限。
pub(crate) fn set_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    let times = std::fs::FileTimes::new().set_modified(mtime);
    let set = || {
        // 目录只能以只读方式打开，普通文件在 Windows 上必须有写权限。
        let file = if path.is_dir() {
            open_dir(path)?
        } else {
            std::fs::OpenOptions::new().write(true).open(path)?
        };
        file.set_times(times)
    };
    match set() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => with_writable(path, set),
        other => other,
    }
}

#[cfg(not(windows))]
fn open_dir(path: &Path) -> io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(windows)]
fn open_dir(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// 临时赋予写权限执行 `f`，结束后恢复。
fn with_writable<T>(path: &Path, f: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let original = std::fs::metadata(path)?.permissions();
    let mut relaxed = original.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        relaxed.set_mode(original.mode() | 0o200);
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    relaxed.set_readonly(false);
    std::fs::set_permissions(path, relaxed)?;
    let result = f();
    std::fs::set_permissions(path, original)?;
    result
}

/// 改写文件内容但保留 mtime 与权限，供缓存重定位使用。
pub fn rewrite_preserving(path: &Path, data: &[u8]) -> io::Result<()> {
    let mtime = std::fs::metadata(path)?.modified()?;
    let write = || std::fs::write(path, data);
    match write() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => with_writable(path, write)?,
        other => other?,
    }
    set_mtime(path, mtime)
}

/// 先写临时文件再改名，避免留下半截内容。会穿透符号链接写到真实文件。
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = unique_sibling(&target);
    let result = (|| {
        std::fs::write(&tmp, data)?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 让已有的链接 `link` 改为指向 `target`。
pub(crate) fn replace_link(link: &Path, target: &Path) -> io::Result<()> {
    let fresh = unique_sibling(link);
    make_link(link, target, &fresh)?;
    remove_any(link)?;
    std::fs::rename(&fresh, link)
}

/// 删除文件、链接或整个目录；不跟随链接，不存在视为成功。
pub fn remove_any(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let remove = || {
        if meta.is_dir() {
            return std::fs::remove_dir_all(path);
        }
        std::fs::remove_file(path).or_else(|e| {
            // Windows 的目录型链接要按目录删除。
            if meta.file_type().is_symlink() {
                std::fs::remove_dir(path)
            } else {
                Err(e)
            }
        })
    };
    match remove() {
        // 部分包管理器会把目录设为只读；文件也可能带有禁止删除的 ACL。
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_removable(path, &meta)?;
            remove()
        }
        other => other,
    }
}

fn make_removable(path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // 已锁定的文件连 ACL 都改不了，必须先去掉标志。
        meta::unlock(path, meta)?;
        meta::clear_acl(path)?;
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let mut perm = meta.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o700);
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(path, perm)?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        make_removable(&entry.path(), &entry.path().symlink_metadata()?)?;
    }
    Ok(())
}

/// 带有“已锁定”或“只能追加”标志。只有 macOS 有这类标志；克隆会把它们一并带过来，
/// 带着它们的文件、目录与链接以后改不了也删不掉。
pub fn is_locked(id: &FileId) -> bool {
    #[cfg(target_os = "macos")]
    return id.flags & meta::LOCKED != 0;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        false
    }
}

/// 去掉 `path` 上的这类标志，不跟随链接；没有时什么都不做。只用于自己刚做出来的副本。
pub(crate) fn unlock(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return meta::unlock(path, &path.symlink_metadata()?);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

/// 规范化路径；在 Windows 上去掉 `\\?\` 前缀，否则许多外部工具无法识别。
pub fn canonical(path: &Path) -> PathBuf {
    let Ok(real) = path.canonicalize() else {
        return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    };
    #[cfg(windows)]
    {
        let text = real.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
        }
    }
    real
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// 已锁定的文件、目录与链接连 ACL 都改不了，删除之前必须先去掉标志。
    #[test]
    fn removes_locked_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("staged");
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        std::fs::write(dir.join("inner/file"), "x").unwrap();
        std::os::unix::fs::symlink("file", dir.join("inner/link")).unwrap();
        let locked = [
            dir.join("inner/file"),
            dir.join("inner/link"),
            dir.join("inner"),
            dir.clone(),
        ];
        let done = std::process::Command::new("/usr/bin/chflags")
            .args(["-h", "uchg"])
            .args(&locked)
            .status()
            .unwrap();
        assert!(done.success());
        assert!(is_locked(&FileId::read(&dir.join("inner/link")).unwrap()));
        remove_any(&dir).unwrap();
        assert!(!dir.exists());
    }

    /// 系统的拷贝会把锁定标志带到副本上；副本是新的，不能带着它。
    #[test]
    fn a_copy_of_a_locked_file_is_not_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        std::fs::write(&src, "x").unwrap();
        let flags = |how: &str| {
            let done = std::process::Command::new("/usr/bin/chflags")
                .arg(how)
                .arg(&src)
                .status()
                .unwrap();
            assert!(done.success());
        };
        flags("uchg");
        let copied = copy_file(&src, &dst);
        let locked = FileId::read(&dst).map(|id| is_locked(&id));
        flags("nouchg");
        let _ = unlock(&dst);
        copied.unwrap();
        assert!(!locked.unwrap());
        assert_eq!(std::fs::read(&dst).unwrap(), b"x");
    }
}
