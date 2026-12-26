//! macOS：找出哪些文件还能被某个进程改写。
//!
//! 只看得到本用户的进程；其他用户与 root 的进程需要特权才能查询。查不到不等于没有持有，
//! 因此另外找出这些进程里可能碰到用户文件的那一部分，见 [`Strangers`]。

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

/// 进程的属主、父进程与标志；进程已经退出时为 `None`。任何用户的进程都能查询。
fn brief(pid: i32) -> Option<libc::proc_bsdshortinfo> {
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as i32;
    // SAFETY: 结构体是纯数据，零值合法；大小如实传入。
    unsafe {
        let mut out: libc::proc_bsdshortinfo = std::mem::zeroed();
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut out).cast(),
            size,
        );
        (n == size).then_some(out)
    }
}

/// 有控制终端。
const HAS_TERMINAL: u32 = 0x40;
/// 系统为每个终端窗口启动的登录程序。它以 root 身份运行，只守着终端，不打开用户的文件。
const LOGIN: &[u8] = b"/usr/bin/login";
/// 普通用户的编号从这里开始，更小的是系统服务的账号。
const FIRST_USER: u32 = 500;

/// 进程的程序路径；查不到时为空。
fn program(pid: i32) -> Vec<u8> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: 缓冲区长度如实传入。
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    buf.truncate(usize::try_from(n).unwrap_or(0));
    buf
}
/// 向上查找祖先进程的层数。
const MAX_ANCESTORS: usize = 32;

/// 无法查询、却可能持有用户文件的进程。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Strangers {
    /// 由本用户启动、以其他身份运行的进程（例如 `sudo`）：有控制终端，或祖先里有本用户的进程。
    /// 它们可能打开着任何文件。
    pub near: Vec<i32>,
    /// 还有其他普通用户的进程，它们只能改写权限允许别人写入的文件。
    /// 系统服务（root 与各个服务账号的后台进程）不算：否则任何时候都无法去重。
    pub others: bool,
}

impl Strangers {
    /// 无法排除有进程还能改写权限位为 `mode` 的文件。
    pub fn may_hold(&self, mode: u32) -> bool {
        !self.near.is_empty() || (self.others && mode & 0o022 != 0)
    }

    /// 同上，另外考虑属主与 ACL：属主是别人，或 ACL 可能授予了别人写入权限的文件，
    /// 权限位看不出来。`path` 是这个文件此刻所在的位置。
    pub fn may_hold_file(&self, id: &super::FileId, path: &std::path::Path) -> bool {
        // SAFETY: 不涉及内存。
        let me = unsafe { libc::getuid() };
        self.may_hold(id.mode) || (self.others && (id.uid != me || super::meta::has_acl(path)))
    }

    fn note(&mut self, pid: i32, me: u32) {
        let Some(info) = brief(pid) else {
            return;
        };
        // 本用户的进程查不到，是因为它正在退出。
        if info.pbsi_uid == me || program(pid) == LOGIN {
            return;
        }
        let mut near = info.pbsi_flags & HAS_TERMINAL != 0;
        let mut parent = info.pbsi_ppid;
        for _ in 0..MAX_ANCESTORS {
            if near || parent <= 1 {
                break;
            }
            let Some(above) = i32::try_from(parent).ok().and_then(brief) else {
                break;
            };
            near = above.pbsi_uid == me;
            parent = above.pbsi_ppid;
        }
        if near {
            self.near.push(pid);
        } else if info.pbsi_uid >= FIRST_USER {
            self.others = true;
        }
    }
}

/// 用户声明查不到的进程不会碰这里的文件。普通权限下无从核实，只能由用户担保。
pub const TRUST: &str = "COWWT_IGNORE_UNLISTED";

fn trusted() -> bool {
    static TRUSTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRUSTED.get_or_init(|| std::env::var_os(TRUST).is_some_and(|v| v == "1"))
}

/// 进程的程序名，用于提示。
pub fn name(pid: i32) -> String {
    let path = program(pid);
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
    String::from_utf8_lossy(name).into_owned()
}

/// 此刻无法查询的进程。
pub fn strangers() -> Strangers {
    let mut out = Strangers::default();
    // SAFETY: 不涉及内存。
    let me = unsafe { libc::getuid() };
    for pid in pids() {
        if pid > 0 && !trusted() && !can_list(pid) {
            out.note(pid, me);
        }
    }
    out
}

fn can_list(pid: i32) -> bool {
    let mut fds = [[0u32; 2]; 1];
    // SAFETY: 缓冲区长度如实传入。
    unsafe { libc::proc_pidinfo(pid, PIDLISTFDS, 0, fds.as_mut_ptr().cast(), 8) > 0 }
}

/// 查不到时返回 `false`。
fn open_files(
    pid: i32,
    own: &HashSet<i32>,
    wanted: &HashSet<Key>,
    held: &mut HashSet<Key>,
) -> bool {
    let mut fds = vec![[0u32; 2]; 256];
    let count = loop {
        let bytes = (fds.len() * 8) as i32;
        // SAFETY: 缓冲区长度如实传入。
        let n = unsafe { libc::proc_pidinfo(pid, PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return false;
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
    true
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

/// 哪些文件仍可能被改写。
#[derive(Debug, Default)]
pub struct Held {
    /// 查到有进程持有的文件，以（设备号, inode）表示。
    files: HashSet<Key>,
    strangers: Strangers,
}

impl Held {
    /// 查到有进程持有，或无法排除。`path` 是这个文件此刻所在的位置。
    pub fn contains(&self, id: &super::FileId, path: &std::path::Path) -> bool {
        self.known(id) || self.strangers.may_hold_file(id, path)
    }

    /// 确实查到有进程持有。
    pub fn known(&self, id: &super::FileId) -> bool {
        self.files.contains(&(id.dev, id.ino.0))
    }
}

/// `wanted` 中仍可能被改写的文件。`own` 是本进程自己打开的描述符。
///
/// 调用前这些文件必须已经离开原来的路径：此后不会再有新的持有者。能查询的进程里没查到
/// 就是确定没有；查不到的进程按 [`Strangers`] 保守处理。
pub fn writable(wanted: &HashSet<Key>, own: &HashSet<i32>) -> Held {
    let mut held = Held::default();
    let mut seen = HashSet::new();
    if wanted.is_empty() {
        return held;
    }
    // SAFETY: 不涉及内存。
    let me = unsafe { libc::getuid() };
    // 枚举途中派生的子进程会继承描述符，重复到不再出现新进程为止。
    loop {
        let fresh: Vec<i32> = pids().into_iter().filter(|p| seen.insert(*p)).collect();
        if fresh.is_empty() {
            return held;
        }
        for pid in fresh.into_iter().filter(|p| *p > 0) {
            if !open_files(pid, own, wanted, &mut held.files) && !trusted() {
                held.strangers.note(pid, me);
            }
            // 没有打开任何描述符的进程同样查不出描述符，却可能留着映射。
            mappings(pid, wanted, &mut held.files);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::FileId;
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
        assert_eq!(
            writable(&wanted, &HashSet::new()).files,
            HashSet::from([w, m])
        );
        let own = HashSet::from([writing.as_raw_fd()]);
        assert_eq!(writable(&wanted, &own).files, HashSet::from([m]));
        // SAFETY: 与上面的映射配对。
        unsafe { libc::munmap(map, 16384) };
    }

    /// 系统自己的后台进程查不到，但不算在内，否则任何时候都无法去重。
    #[test]
    fn system_daemons_are_not_strangers() {
        assert!(!can_list(1), "launchd 属于 root");
        let info = brief(1).unwrap();
        assert_eq!((info.pbsi_uid, info.pbsi_ppid), (0, 0));
        let mut found = Strangers::default();
        // SAFETY: 不涉及内存。
        found.note(1, unsafe { libc::getuid() });
        assert_eq!(found, Strangers::default());
        // 打开着终端窗口、有别的系统账号的进程在运行，都不妨碍去重。
        let now = strangers();
        assert!(now
            .near
            .iter()
            .all(|pid| *pid != 1 && program(*pid) != LOGIN));
        // 换一个用户来看，本进程就是查不到的普通用户进程。
        let me = std::process::id() as i32;
        found.note(me, u32::MAX);
        assert!(found.others || found.near == [me]);
        assert!(Strangers {
            near: vec![7],
            others: false
        }
        .may_hold(0o600));
        let others = Strangers {
            near: vec![],
            others: true,
        };
        assert!(others.may_hold(0o664) && !others.may_hold(0o644));

        // 权限位看不出来的两种情况：属主是别人，或 ACL 授予了别人写入权限。
        let tmp = tempfile::tempdir().unwrap();
        let (plain, shared) = (tmp.path().join("plain"), tmp.path().join("shared"));
        for path in [&plain, &shared] {
            std::fs::write(path, "x").unwrap();
        }
        let granted = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow write"])
            .arg(&shared)
            .status()
            .unwrap();
        assert!(granted.success());
        let id = FileId::read(&plain).unwrap();
        assert_eq!(id.mode & 0o022, 0);
        assert!(!others.may_hold_file(&id, &plain));
        assert!(others.may_hold_file(&FileId::read(&shared).unwrap(), &shared));
        let foreign = FileId {
            uid: id.uid + 1,
            ..id
        };
        assert!(others.may_hold_file(&foreign, &plain));
        // 没有其他用户的进程时，这些都不妨碍去重。
        assert!(!Strangers::default().may_hold_file(&foreign, &shared));
    }
}
