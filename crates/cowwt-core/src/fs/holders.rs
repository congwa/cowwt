//! macOS：找出哪些文件还能被某个进程改写。
//!
//! 只看得到本用户的进程；其他用户与 root 的进程需要特权才能查询。

use std::collections::HashSet;

type Key = (u64, u64);

const PIDLISTFDS: i32 = 1;
const FD_VNODE_INFO: i32 = 1;
const FD_TYPE_VNODE: u32 = 1;
/// 只列出由文件支撑的映射，比逐个遍历全部映射快一个数量级。系统头文件未公开它，
/// 不可用时退回公开的 [`REGION_ALL`]。
const REGION_FILES: i32 = 22;
const REGION_ALL: i32 = 8;
const FWRITE: u32 = 2;
const PROT_WRITE: u32 = 2;

/// 与系统头文件中的布局一致，偏移已在 arm64 与 x86_64 上核对。
#[repr(C, align(8))]
struct Buffer<const N: usize>([u8; N]);

impl<const N: usize> Buffer<N> {
    fn u32(&self, at: usize) -> u32 {
        let b = &self.0[at..at + 4];
        u32::from_ne_bytes([b[0], b[1], b[2], b[3]])
    }
    fn u64(&self, at: usize) -> u64 {
        let mut x = [0; 8];
        x.copy_from_slice(&self.0[at..at + 8]);
        u64::from_ne_bytes(x)
    }
}

const VNODE_FDINFO: usize = 176;
const REGION_INFO: usize = 1272;

fn pids() -> Vec<i32> {
    let mut buf = vec![0i32; 4096];
    loop {
        let bytes = (buf.len() * 4) as i32;
        // SAFETY: 缓冲区长度如实传入。
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
        let n = usize::try_from(n).unwrap_or(0);
        if n < buf.len() {
            buf.truncate(n);
            return buf;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

fn open_files(pid: i32, own: &HashSet<i32>, wanted: &HashSet<Key>, held: &mut HashSet<Key>) {
    let mut fds = vec![[0u32; 2]; 256];
    let count = loop {
        let bytes = (fds.len() * 8) as i32;
        // SAFETY: 缓冲区长度如实传入。
        let n = unsafe { libc::proc_pidinfo(pid, PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return;
        }
        let n = n as usize / 8;
        if n < fds.len() {
            break n;
        }
        fds.resize(fds.len() * 2, [0; 2]);
    };
    let me = std::process::id() as i32;
    for &[fd, kind] in &fds[..count] {
        if kind != FD_TYPE_VNODE || (pid == me && own.contains(&(fd as i32))) {
            continue;
        }
        let mut info = Buffer([0u8; VNODE_FDINFO]);
        // SAFETY: 缓冲区大小与 `struct vnode_fdinfo` 一致。
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd as i32,
                FD_VNODE_INFO,
                (&raw mut info).cast(),
                VNODE_FDINFO as i32,
            )
        };
        let key = (u64::from(info.u32(24)), info.u64(32));
        if n > 0 && info.u32(0) & FWRITE != 0 && wanted.contains(&key) {
            held.insert(key);
        }
    }
}

fn mappings(pid: i32, wanted: &HashSet<Key>, held: &mut HashSet<Key>) {
    let mut flavor = REGION_FILES;
    let mut at = 0u64;
    loop {
        let mut info = Buffer([0u8; REGION_INFO]);
        // SAFETY: 缓冲区大小与 `struct proc_regionwithpathinfo` 一致。
        let n = unsafe {
            libc::proc_pidinfo(pid, flavor, at, (&raw mut info).cast(), REGION_INFO as i32)
        };
        if n <= 0 {
            // EINVAL 既可能是没有更多映射，也可能是系统不认识这个查询。
            if flavor == REGION_FILES && at == 0 {
                flavor = REGION_ALL;
                continue;
            }
            return;
        }
        let key = (u64::from(info.u32(96)), info.u64(104));
        // 目前只读、但之后可以改成可写的映射同样算作持有。
        if (info.u32(0) | info.u32(4)) & PROT_WRITE != 0 && wanted.contains(&key) {
            held.insert(key);
        }
        let next = info.u64(80).saturating_add(info.u64(88));
        if next <= at {
            return;
        }
        at = next;
    }
}

/// `wanted` 中仍可能被改写的文件，以（设备号, inode）表示。`own` 是本进程自己打开的描述符。
///
/// 调用前这些文件必须已经离开原来的路径：此后不会再有新的持有者，没查到就是确定没有。
pub fn writable(wanted: &HashSet<Key>, own: &HashSet<i32>) -> HashSet<Key> {
    let mut held = HashSet::new();
    let mut seen = HashSet::new();
    if wanted.is_empty() {
        return held;
    }
    // 枚举途中派生的子进程会继承描述符，重复到不再出现新进程为止。
    loop {
        let fresh: Vec<i32> = pids().into_iter().filter(|p| seen.insert(*p)).collect();
        if fresh.is_empty() {
            return held;
        }
        for pid in fresh {
            open_files(pid, own, wanted, &mut held);
            mappings(pid, wanted, &mut held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn finds_writers_and_mappings_but_not_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |n: &str| {
            let p = tmp.path().join(n);
            std::fs::write(&p, vec![b'x'; 16384]).unwrap();
            let m = p.metadata().unwrap();
            (p, (m.dev(), m.ino()))
        };
        let (reader, r) = make("reader");
        let (writer, w) = make("writer");
        let (mapped, m) = make("mapped");
        let (_, idle) = make("idle");
        let wanted = HashSet::from([r, w, m, idle]);
        let _reading = std::fs::File::open(reader).unwrap();
        let writing = std::fs::File::options().write(true).open(writer).unwrap();
        let file = std::fs::File::options().read(true).write(true).open(mapped);
        // SAFETY: 映射长度与文件一致，测试结束前解除。
        let map = unsafe {
            let fd = file.as_ref().unwrap().as_raw_fd();
            libc::mmap(std::ptr::null_mut(), 16384, 3, libc::MAP_SHARED, fd, 0)
        };
        drop(file);
        assert_eq!(writable(&wanted, &HashSet::new()), HashSet::from([w, m]));
        let own = HashSet::from([writing.as_raw_fd()]);
        assert_eq!(writable(&wanted, &own), HashSet::from([m]));
        // SAFETY: 与上面的映射配对。
        unsafe { libc::munmap(map, 16384) };
    }
}
