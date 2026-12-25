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
