//! macOS：APFS `clonefile(2)`，支持整目录单次调用。

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub const MECHANISM: &str = "clonefile(2)";

const CLONE_NOFOLLOW: u32 = 0x0001;

fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::from)
}

pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    let (s, d) = (cstr(src)?, cstr(dst)?);
    // SAFETY: 两个指针都指向在调用期间有效的 NUL 结尾字符串。
    let rc = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn clone_handle(src: &std::fs::File, dst: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let d = cstr(dst)?;
    // SAFETY: 描述符有效，路径指针在调用期间指向 NUL 结尾字符串。
    match unsafe { libc::fclonefileat(src.as_raw_fd(), libc::AT_FDCWD, d.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn clone_dir(src: &Path, dst: &Path) -> Option<io::Result<()>> {
    Some(clone_file(src, dst))
}

/// 网络卷与自动挂载点。服务器没有响应时，访问它们会一直等待。
pub fn slow_mounts() -> Vec<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: 第一次只询问数量；第二次给出的长度与缓冲区一致，内核写入的条数不会超过它。
    // `MNT_NOWAIT` 使用已有的信息，不去询问服务器。
    let mounts = unsafe {
        let count = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        let room = usize::try_from(count).unwrap_or(0) + 8;
        let mut all: Vec<libc::statfs> = Vec::with_capacity(room);
        let size = room * size_of::<libc::statfs>();
        let count = libc::getfsstat(all.as_mut_ptr(), size as i32, libc::MNT_NOWAIT);
        all.set_len(usize::try_from(count).unwrap_or(0).min(room));
        all
    };
    let slow = mounts
        .iter()
        .filter(|m| m.f_flags & libc::MNT_LOCAL as u32 == 0);
    slow.map(|m| {
        // SAFETY: 内核写入的挂载点以零结尾。
        let at = unsafe { CStr::from_ptr(m.f_mntonname.as_ptr()) };
        std::ffi::OsStr::from_bytes(at.to_bytes()).into()
    })
    .collect()
}

pub fn filesystem_name(path: &Path) -> Option<String> {
    let p = cstr(path).ok()?;
    // SAFETY: statfs 是纯数据结构，零值合法；调用成功后字段由内核填充。
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(p.as_ptr(), &mut st) != 0 {
            return None;
        }
        let name = CStr::from_ptr(st.f_fstypename.as_ptr());
        Some(name.to_string_lossy().to_uppercase())
    }
}
