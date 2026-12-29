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
mod replica;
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
#[cfg(target_os = "macos")]
pub use imp::slow_mounts;
/// 访问时可能要等很久的挂载点；只在 macOS 上查询。
#[cfg(not(target_os = "macos"))]
pub fn slow_mounts() -> Vec<std::path::PathBuf> {
    Vec::new()
}
pub use rename::installs_exclusively;
pub use rename::rename_new;
#[cfg(target_os = "macos")]
pub use rename::swap;
pub use replica::{can_clone, clone_file, clone_handle, clone_tree, copy_file, copy_tree};
pub(crate) use replica::{clone_dir, copy_dir_attrs, is_locked, make_link};
pub use stat::{Kind, Stat};
pub(crate) use tree::is_elsewhere;
pub use tree::{scan, Gap, Scanned, TreeScan, Why};

use cowwt_git_shim::lang::pick;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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

/// 当前平台使用的克隆机制名称。
pub fn mechanism() -> &'static str {
    imp::MECHANISM
}

/// `path` 所在卷的文件系统名称，仅用于展示。
pub fn filesystem_name(path: &Path) -> String {
    imp::filesystem_name(path).unwrap_or_else(|| pick("未知", "unknown").into())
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
pub fn set_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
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
        let link = FileId::read(&dir.join("inner/link")).unwrap();
        assert!(replica::is_locked(&link));
        remove_any(&dir).unwrap();
        assert!(!dir.exists());
    }
}
