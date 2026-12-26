//! hook 里查明 git 命令最初在哪个目录执行。
//!
//! git 执行 post-checkout 时，当前目录已经是新工作区，也没有环境变量指出原来的目录。
//! 但等待 hook 结束的 git 进程本身还停在原处，因此沿父进程往上找。

use std::path::{Path, PathBuf};

/// hook 与 git 之间通常只隔着一层 shell。
const MAX_DEPTH: usize = 8;

/// 最近的一个当前目录不在 `inside` 里的祖先进程所在的目录。平台不支持查询时返回 `None`。
pub fn outside(inside: &Path) -> Option<PathBuf> {
    let mut pid = std::process::id();
    for _ in 0..MAX_DEPTH {
        pid = imp::parent(pid).filter(|&p| p > 1)?;
        let dir = crate::fs::canonical(&imp::cwd(pid)?);
        if !dir.starts_with(inside) {
            return Some(dir);
        }
    }
    None
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    /// 查询失败时返回 `None`。
    fn query<T>(pid: u32, flavor: i32) -> Option<T> {
        let size = std::mem::size_of::<T>() as i32;
        // SAFETY: T 是与 flavor 对应的纯数据结构，零值合法；大小如实传入。
        unsafe {
            let mut out: T = std::mem::zeroed();
            let n = libc::proc_pidinfo(pid as i32, flavor, 0, (&raw mut out).cast(), size);
            (n == size).then_some(out)
        }
    }

    pub fn parent(pid: u32) -> Option<u32> {
        query::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO).map(|i| i.pbi_ppid)
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let info: libc::proc_vnodepathinfo = query(pid, libc::PROC_PIDVNODEPATHINFO)?;
        let path = info.pvi_cdir.vip_path.as_flattened();
        let bytes: Vec<u8> = path
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        (!bytes.is_empty()).then(|| OsStr::from_bytes(&bytes).into())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;

    pub fn parent(pid: u32) -> Option<u32> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = text.lines().find_map(|l| l.strip_prefix("PPid:"))?;
        line.trim().parse().ok()
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    use std::path::PathBuf;

    pub fn parent(_: u32) -> Option<u32> {
        None
    }

    pub fn cwd(_: u32) -> Option<PathBuf> {
        None
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn reads_the_directory_of_a_process() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(imp::cwd(std::process::id()), Some(here));
        let parent = std::os::unix::process::parent_id();
        assert_eq!(imp::parent(std::process::id()), Some(parent));
    }
}
