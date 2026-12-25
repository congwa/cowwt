//! 跨平台写时复制引擎。
//!
//! 能力以真实探测为准：不根据文件系统名字猜测，而是试着克隆一个文件。

mod extent;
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

pub use extent::first_extent;
pub use stat::{Kind, Stat};
pub use tree::{clone_tree, copy_tree, scan_tree, TreeScan, TreeStats};

use cowwt_git_shim::lang::pick;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

/// 并发上限：克隆主要受元数据锁限制，线程再多只会互相等待。
const MAX_THREADS: usize = 8;

/// 克隆专用线程池。
pub fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads(cpus.min(MAX_THREADS))
            .build()
            .expect("cannot create the thread pool")
    })
}

/// 以写时复制方式克隆单个文件或符号链接，保留 mtime 与权限。
///
/// 目标必须不存在。文件系统不支持时返回错误，绝不静默退化为字节拷贝。
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    imp::clone_file(src, dst)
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

/// 删除文件、链接或整个目录；不跟随链接，不存在视为成功。
pub fn remove_any(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return remove_tree(path);
    }
    std::fs::remove_file(path).or_else(|e| {
        // Windows 的目录型链接要按目录删除。
        if meta.file_type().is_symlink() {
            std::fs::remove_dir(path)
        } else {
            Err(e)
        }
    })
}

/// 删除目录树；遇到只读目录（部分包管理器会这样设置）时放开权限重试。
fn remove_tree(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_dirs_writable(path)?;
            std::fs::remove_dir_all(path)
        }
        other => other,
    }
}

fn make_dirs_writable(dir: &Path) -> io::Result<()> {
    let mut perm = std::fs::metadata(dir)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o700);
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(dir, perm)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_dirs_writable(&entry.path())?;
        }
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
