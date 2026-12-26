//! macOS：找出哪些文件还被某个进程打开或映射着。
//!
//! 只看得到本用户的进程；其他用户与 root 的进程需要特权才能查询。查不到不等于没有持有，
//! 因此另外找出这些进程里可能碰到用户文件的那一部分，见 [`Strangers`]。在沙箱里运行时
//! 连本用户的进程也可能不许查询，此时一律按无法确认处理。

use crate::sched::{self, Channel};
use std::collections::HashSet;

type Key = (u64, u64);

const PIDLISTFDS: i32 = 1;
const FD_VNODE_INFO: i32 = 1;
const FD_TYPE_VNODE: u32 = 1;
/// 只列出由文件支撑的映射，比逐个遍历全部映射快一个数量级。系统头文件未公开它，
/// 不可用时退回公开的 [`REGION_ALL`]。
const REGION_FILES: i32 = 22;
const REGION_ALL: i32 = 8;
const PROT_WRITE: u32 = 2;
const FWRITE: u32 = 2;
/// 写时复制的私有映射：对它的写入只留在那个进程自己的内存里，到不了文件。
/// 每一页都已经被写过的私有映射，系统报告的值与共享映射相同，仍按能改写文件对待。
const SM_COW: u32 = 1;
/// 只为接收变更通知而打开，不能读写，也不妨碍文件被换掉。
const O_EVTONLY: u32 = 0x8000;

/// 上一次系统调用失败是因为不许查询，而不是进程已经退出。
fn denied() -> bool {
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn clear_errno() {
    // SAFETY: 指针指向本线程的 errno。
    unsafe { *libc::__error() = 0 };
}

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

/// 全部进程；系统不许列出时为 `None`。
fn pids() -> Option<Vec<i32>> {
    let mut buf = vec![0i32; 4096];
    loop {
        let bytes = (buf.len() * 4) as i32;
        // SAFETY: 缓冲区长度如实传入。
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
        // 至少有本进程自己。
        let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
        if n < buf.len() {
            buf.truncate(n);
            return Some(buf);
        }
        buf.resize(buf.len() * 2, 0);
    }
}

/// 进程的属主、父进程与标志；进程已经退出或不许查询时为 `None`，后者可用 [`denied`] 分辨。
/// 不在沙箱里时，任何用户的进程都能查询。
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
    /// 系统不许查询其他进程（例如在沙箱里运行），任何文件都可能正被打开着。
    pub blind: bool,
}

impl Strangers {
    /// 无法排除有进程还能改写权限位为 `mode` 的文件。
    pub fn may_hold(&self, mode: u32) -> bool {
        self.blind || !self.near.is_empty() || (self.others && mode & 0o022 != 0)
    }

    /// 同上，另外考虑属主与 ACL：属主是别人，或 ACL 可能授予了别人写入权限的文件，
    /// 权限位看不出来。`path` 是这个文件此刻所在的位置。
    pub fn may_hold_file(&self, id: &super::FileId, path: &std::path::Path) -> bool {
        // SAFETY: 不涉及内存。
        let me = unsafe { libc::getuid() };
        self.may_hold(id.mode) || (self.others && (id.uid != me || super::meta::has_acl(path)))
    }

    /// 记下一个查不出描述符的进程；`refused` 表示原因是不许查询。
    fn note(&mut self, pid: i32, me: u32, refused: bool) {
        let Some(info) = brief(pid) else {
            // 连属主都不许查询，只会发生在沙箱里。
            self.blind |= denied();
            return;
        };
        if info.pbsi_uid == me {
            // 本用户的进程本该查得到：不是正在退出，就是沙箱不许查询。
            self.blind |= refused;
            return;
        }
        if program(pid) == LOGIN {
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

/// 此刻无法查询的进程；用户已经担保时视为没有。
pub fn strangers() -> Strangers {
    if trusted() {
        return Strangers::default();
    }
    unlisted()
}

/// 此刻无法查询的进程，不理会用户的担保。
pub fn unlisted() -> Strangers {
    let mut out = Strangers::default();
    // SAFETY: 不涉及内存。
    let me = unsafe { libc::getuid() };
    let Some(all) = pids() else {
        out.blind = true;
        return out;
    };
    for pid in all {
        if pid > 0 && !can_list(pid) {
            let refused = denied();
            out.note(pid, me, refused);
        }
    }
    out
}

fn can_list(pid: i32) -> bool {
    let mut fds = [[0u32; 2]; 1];
    clear_errno();
    // SAFETY: 缓冲区长度如实传入。
    unsafe { libc::proc_pidinfo(pid, PIDLISTFDS, 0, fds.as_mut_ptr().cast(), 8) > 0 }
}

/// 查不出描述符的原因。
enum Unlisted {
    /// 进程已经退出，或者一个描述符也没有。
    Nothing,
    /// 系统不许查询。
    Refused,
}

/// 查到有进程持有的文件，以（设备号, inode）表示。
#[derive(Debug, Default)]
struct Found {
    /// 被打开或映射着的，只读的也算。
    any: HashSet<Key>,
    /// 其中持有者能够改写内容的。
    writers: HashSet<Key>,
}

impl Found {
    fn add(&mut self, key: Key, writable: bool) {
        self.any.insert(key);
        if writable {
            self.writers.insert(key);
        }
    }
}

/// 把 `pid` 打开着的 `wanted` 记入 `found`。只读的也算：文件被换掉之后，它读不到别人
/// 此后写入的内容，加在上面的文件锁也不再起作用。
fn open_files(
    pid: i32,
    own: &HashSet<i32>,
    wanted: &HashSet<Key>,
    found: &mut Found,
) -> Result<(), Unlisted> {
    let mut fds = vec![[0u32; 2]; 256];
    let count = loop {
        let bytes = (fds.len() * 8) as i32;
        clear_errno();
        // SAFETY: 缓冲区长度如实传入。
        let n = unsafe { libc::proc_pidinfo(pid, PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return Err(if denied() {
                Unlisted::Refused
            } else {
                Unlisted::Nothing
            });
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
        let flags = info.u32(0);
        if n > 0 && flags & O_EVTONLY == 0 && wanted.contains(&key) {
            found.add(key, flags & FWRITE != 0);
        }
    }
    Ok(())
}

/// 把 `pid` 映射着的 `wanted` 记入 `found`。
fn mappings(pid: i32, wanted: &HashSet<Key>, found: &mut Found) {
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
        if wanted.contains(&key) {
            // 目前只读、但之后可以改成可写的映射同样能改写文件；私有映射的保护位里
            // 总带着写入，却改不了文件。
            let writable = (info.u32(0) | info.u32(4)) & PROT_WRITE != 0;
            found.add(key, writable && !private(pid, flavor, &info));
        }
        let next = info.u64(80).saturating_add(info.u64(88));
        if next <= at {
            return;
        }
        at = next;
    }
}

/// `info` 描述的映射是不是写时复制的私有映射。查不出来时按不是处理。
fn private(pid: i32, flavor: i32, info: &Buffer<REGION_INFO>) -> bool {
    if flavor == REGION_ALL {
        return info.u32(60) == SM_COW;
    }
    // 只列文件映射的查询不填共享方式，对这一个区域再问一次。
    let at = info.u64(80);
    let mut full = Buffer([0u8; REGION_INFO]);
    // SAFETY: 缓冲区大小与 `struct proc_regionwithpathinfo` 一致。
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            REGION_ALL,
            at,
            (&raw mut full).cast(),
            REGION_INFO as i32,
        )
    };
    let same = full.u64(80) == at && (full.u32(96), full.u64(104)) == (info.u32(96), info.u64(104));
    n > 0 && same && full.u32(60) == SM_COW
}

/// 哪些文件仍被打开或映射着。
#[derive(Debug, Default)]
pub struct Held {
    /// 查到有进程持有的文件，以（设备号, inode）表示。
    files: HashSet<Key>,
    /// 其中持有者能够改写内容的。
    writers: HashSet<Key>,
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

    /// 确实查到有进程能够改写它。只读的持有者不算：它改不了内容。
    pub fn known_writer(&self, id: &super::FileId) -> bool {
        self.writers.contains(&(id.dev, id.ino.0))
    }

    /// 查到有进程能够改写它，或无法排除。`path` 是这个文件此刻所在的位置。
    pub fn may_be_written(&self, id: &super::FileId, path: &std::path::Path) -> bool {
        self.known_writer(id) || self.strangers.may_hold_file(id, path)
    }
}

/// `wanted` 中仍被某个进程打开或映射着的文件。`own` 是本进程自己打开的描述符。
///
/// 这些文件已经离开原来的路径时，此后不会再有新的持有者：能查询的进程里没查到就是确定
/// 没有；查不到的进程按 [`Strangers`] 保守处理。文件还在原路径上时，结果只说明此刻的情况。
pub fn in_use(wanted: &HashSet<Key>, own: &HashSet<i32>) -> Held {
    if wanted.is_empty() {
        return Held::default();
    }
    let (found, strangers) = survey(|pid, found, strangers, me| {
        if let Err(why) = open_files(pid, own, wanted, found) {
            if !trusted() {
                strangers.note(pid, me, matches!(why, Unlisted::Refused));
            }
        }
        // 没有打开任何描述符的进程同样查不出描述符，却可能留着映射。
        mappings(pid, wanted, found);
    });
    Held {
        files: found.any,
        writers: found.writers,
        strangers,
    }
}

/// `wanted` 中此刻有可写映射的文件，以及能否确认没有遗漏本用户的进程。
///
/// 经映射写入不更新修改时间，映射还在时文件身份看不出这种改动；解除之后才看得出。
pub fn mapped_writable(wanted: &HashSet<Key>) -> (HashSet<Key>, bool) {
    if wanted.is_empty() {
        return (HashSet::new(), true);
    }
    let (found, strangers) = survey(|pid, found, strangers, me| {
        if !can_list(pid) && !trusted() {
            let refused = denied();
            strangers.note(pid, me, refused);
        }
        mappings(pid, wanted, found);
    });
    (found.writers, !strangers.blind)
}

/// 对每个进程执行一次 `visit`，汇总结果。进程很多，逐个查询的时间几乎全花在系统调用上，
/// 因此交给调度器分给几个线程：线程数受配置、单进程上限与跨进程配额约束。
/// 枚举途中派生的子进程会继承描述符，重复到不再出现新进程为止。
fn survey(visit: impl Fn(i32, &mut Found, &mut Strangers, u32) + Sync) -> (Found, Strangers) {
    let mut seen = HashSet::new();
    // SAFETY: 不涉及内存。
    let me = unsafe { libc::getuid() };
    let (mut found, mut strangers) = (Found::default(), Strangers::default());
    let one = |pid: i32| {
        let mut out = (Found::default(), Strangers::default());
        visit(pid, &mut out.0, &mut out.1, me);
        out
    };
    loop {
        let Some(all) = pids() else {
            strangers.blind |= !trusted();
            return (found, strangers);
        };
        let fresh: Vec<i32> = all
            .into_iter()
            .filter(|p| *p > 0 && seen.insert(*p))
            .collect();
        if fresh.is_empty() {
            return (found, strangers);
        }
        let parts = sched::map(Channel::Read, fresh.clone(), |pid| Ok(one(pid)))
            // 调度器只会因为被要求停下而失败；这里的结论关系到文件能不能动，照样查完。
            .unwrap_or_else(|_| fresh.into_iter().map(one).collect());
        for (part, unknown) in parts {
            found.any.extend(part.any);
            found.writers.extend(part.writers);
            strangers.near.extend(unknown.near);
            strangers.others |= unknown.others;
            strangers.blind |= unknown.blind;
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
    fn finds_every_holder_except_watchers() {
        use std::os::unix::fs::OpenOptionsExt;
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
        let (viewed, v) = make("viewed");
        let (watched, e) = make("watched");
        let (_, idle) = make("idle");
        let wanted = HashSet::from([r, w, m, v, e, idle]);
        let _reading = std::fs::File::open(reader).unwrap();
        let writing = std::fs::File::options().write(true).open(writer).unwrap();
        let _watching = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_EVTONLY)
            .open(watched)
            .unwrap();
        let map = |path, prot| {
            let file = std::fs::File::options().read(true).write(true).open(path);
            // SAFETY: 映射长度与文件一致，测试结束前解除。
            unsafe {
                let fd = file.as_ref().unwrap().as_raw_fd();
                libc::mmap(std::ptr::null_mut(), 16384, prot, libc::MAP_SHARED, fd, 0)
            }
        };
        let maps = [
            map(mapped, libc::PROT_READ | libc::PROT_WRITE),
            map(viewed, libc::PROT_READ),
        ];
        assert_eq!(
            in_use(&wanted, &HashSet::new()).files,
            HashSet::from([r, w, m, v])
        );
        let own = HashSet::from([writing.as_raw_fd()]);
        assert_eq!(in_use(&wanted, &own).files, HashSet::from([r, m, v]));
        // 以可读写方式打开后建立的只读映射，之后仍可以改成可写。
        let (found, complete) = mapped_writable(&wanted);
        assert_eq!(found, HashSet::from([m, v]));
        assert!(complete);
        for at in maps {
            // SAFETY: 与上面的映射配对。
            unsafe { libc::munmap(at, 16384) };
        }
        assert!(mapped_writable(&wanted).0.is_empty());
    }

    /// 私有映射的保护位里总带着写入，对它的写入却到不了文件：算持有者，不算写入者。
    #[test]
    fn private_mappings_cannot_change_the_file() {
        const LEN: usize = 16384 * 8;
        let tmp = tempfile::tempdir().unwrap();
        let make = |n: &str| {
            let p = tmp.path().join(n);
            std::fs::write(&p, vec![b'x'; LEN]).unwrap();
            let m = p.metadata().unwrap();
            (p, (m.dev(), m.ino()))
        };
        let (viewed, v) = make("viewed");
        let (copied, c) = make("copied");
        let (shared, s) = make("shared");
        let map = |path, write: bool, flags| {
            let file = std::fs::File::options().read(true).write(write).open(path);
            let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
            // SAFETY: 映射长度与文件一致，测试结束前解除。
            let at = unsafe {
                let fd = file.as_ref().unwrap().as_raw_fd();
                libc::mmap(std::ptr::null_mut(), LEN, prot, flags, fd, 0)
            };
            assert_ne!(at, libc::MAP_FAILED);
            at
        };
        let maps = [
            map(viewed, false, libc::MAP_PRIVATE),
            map(copied, true, libc::MAP_PRIVATE),
            // 只有一个进程在用的共享映射，系统报告的共享方式与私有映射相近，不能混淆。
            map(shared, true, libc::MAP_SHARED),
        ];
        // SAFETY: 第二个映射可写，写入只留在本进程的内存里。
        unsafe { maps[1].cast::<u8>().write(b'y') };
        let wanted = HashSet::from([v, c, s]);
        let held = in_use(&wanted, &HashSet::new());
        assert_eq!(held.files, wanted);
        assert_eq!(held.writers, HashSet::from([s]));
        assert_eq!(mapped_writable(&wanted).0, HashSet::from([s]));
        for at in maps {
            // SAFETY: 与上面的映射配对。
            unsafe { libc::munmap(at, LEN) };
        }
    }

    /// 查询用的线程同样受配置与调度器的上限约束。
    #[test]
    fn the_survey_obeys_the_thread_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let peak = |jobs| {
            let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
            sched::set_jobs(jobs);
            survey(|_, _, _, _| {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_micros(200));
                now.fetch_sub(1, Ordering::SeqCst);
            });
            sched::set_jobs(0);
            most.into_inner()
        };
        assert!((1..=4).contains(&peak(0)));
        assert_eq!(peak(1), 1);
    }

    /// 查询被拒绝与进程已经退出是两回事：前者意味着什么都看不到。
    #[test]
    fn a_refused_query_is_not_an_exited_process() {
        // SAFETY: 不涉及内存。
        let me = unsafe { libc::getuid() };
        let own = std::process::id() as i32;
        let mut found = Strangers::default();
        found.note(own, me, false);
        assert_eq!(found, Strangers::default());
        found.note(own, me, true);
        assert!(found.blind && found.may_hold(0o600));
        // 不存在的进程不说明任何问题。
        let mut found = Strangers::default();
        found.note(i32::MAX - 1, me, false);
        assert_eq!(found, Strangers::default());
    }

    /// 系统自己的后台进程查不到，但不算在内，否则任何时候都无法去重。
    #[test]
    fn system_daemons_are_not_strangers() {
        assert!(!can_list(1), "launchd 属于 root");
        let info = brief(1).unwrap();
        assert_eq!((info.pbsi_uid, info.pbsi_ppid), (0, 0));
        let mut found = Strangers::default();
        // SAFETY: 不涉及内存。
        found.note(1, unsafe { libc::getuid() }, true);
        assert_eq!(found, Strangers::default());
        // 打开着终端窗口、有别的系统账号的进程在运行，都不妨碍去重。
        let now = strangers();
        assert!(now
            .near
            .iter()
            .all(|pid| *pid != 1 && program(*pid) != LOGIN));
        // 换一个用户来看，本进程就是查不到的普通用户进程。
        let me = std::process::id() as i32;
        found.note(me, u32::MAX, true);
        assert!(found.others || found.near == [me]);
        assert!(Strangers {
            near: vec![7],
            ..Strangers::default()
        }
        .may_hold(0o600));
        let others = Strangers {
            others: true,
            ..Strangers::default()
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
