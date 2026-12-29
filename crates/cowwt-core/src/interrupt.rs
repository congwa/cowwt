//! 中断处理：收到 Ctrl+C 或终止信号时只置标记，由编排层在安全点回滚。

use cowwt_git_shim::lang::pick;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// 被信号中断时的退出码（128 + SIGINT）。
pub const EXIT_CODE: i32 = 130;

pub fn requested() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

/// 若已请求中断则返回错误，供长流程在各阶段之间检查。
pub fn check() -> anyhow::Result<()> {
    let stop = requested() && SHIELDS.load(Ordering::Relaxed) == 0;
    anyhow::ensure!(!stop, pick("操作被中断", "interrupted"));
    Ok(())
}

static SHIELDS: AtomicUsize = AtomicUsize::new(0);

/// 持有期间 [`check`] 不报错。用于停在中途反而有害的收尾工作，例如回滚。
pub struct Shield(());

pub fn shield() -> Shield {
    SHIELDS.fetch_add(1, Ordering::Relaxed);
    Shield(())
}

impl Drop for Shield {
    fn drop(&mut self) {
        SHIELDS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 信号处理函数向它写入，用来唤醒 [`Waiter`]；-1 表示没有人在等。
#[cfg(unix)]
static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
pub fn install() {
    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
        let fd = WAKE.load(Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: write 是异步信号安全的；管道写满时失败也无妨，读端已经会被唤醒。
            unsafe { libc::write(fd, [0u8].as_ptr().cast(), 1) };
        }
    }
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: 处理函数只访问原子变量并调用 write，都是异步信号安全操作。
        unsafe { libc::signal(sig, handler) };
    }
}

#[cfg(windows)]
pub fn install() {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        INTERRUPTED.store(true, Ordering::Relaxed);
        1
    }
    // SAFETY: 传入的是静态函数指针，生命周期覆盖整个进程。
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
}

/// 请子进程自行退出，让它有机会清理。Windows 控制台事件本来就会送达同组的子进程。
pub fn terminate(child: &std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: 子进程尚未被回收，进程号不会被复用。
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// 立即结束自成一组的子进程，以及它启动的全部进程。
pub fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: 子进程尚未被回收，组号就是它的进程号，不会被复用。
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
}

/// 阻塞等待子进程退出，同时能被信号唤醒，不需要轮询。
#[cfg(unix)]
pub struct Waiter {
    read: std::os::fd::OwnedFd,
    /// 等待线程在子进程退出后关闭写端，读端随即得到通知。
    _signals: std::os::fd::OwnedFd,
    exited: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl Waiter {
    pub fn new(child: &std::process::Child) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, OwnedFd};
        let (read, write) = std::io::pipe()?;
        let (exited, done) = std::io::pipe()?;
        let write = OwnedFd::from(write);
        // SAFETY: 描述符有效；非阻塞保证信号处理函数不会卡住。
        unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        WAKE.store(write.as_raw_fd(), Ordering::Relaxed);
        let pid = child.id();
        std::thread::spawn(move || {
            // SAFETY: 零值的 siginfo_t 合法；WNOWAIT 只等待而不回收，进程号不会被复用。
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                while libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                ) == -1
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                }
            }
            drop(done);
        });
        Ok(Self {
            read: read.into(),
            _signals: write,
            exited: exited.into(),
        })
    }

    /// 等到子进程退出时返回真；收到信号或超过 `limit` 时返回假。
    pub fn exited(&self, limit: Option<std::time::Duration>) -> bool {
        use std::os::fd::AsRawFd;
        let watch = |fd: &std::os::fd::OwnedFd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [watch(&self.exited), watch(&self.read)];
        // 已经处理过的信号不再用来唤醒，否则等待宽限期时会空转。
        let count = if limit.is_some() { 1 } else { 2 };
        let timeout = limit.map_or(-1, |d| d.as_millis() as libc::c_int);
        // SAFETY: 数组长度如实传入，描述符在调用期间有效。
        unsafe { libc::poll(fds.as_mut_ptr(), count, timeout) };
        fds[0].revents != 0
    }
}

#[cfg(unix)]
impl Drop for Waiter {
    fn drop(&mut self) {
        WAKE.store(-1, Ordering::Relaxed);
    }
}

/// Windows 控制台事件会直接送达子进程，等它自己退出即可。
#[cfg(not(unix))]
pub struct Waiter;

#[cfg(not(unix))]
impl Waiter {
    pub fn new(_: &std::process::Child) -> std::io::Result<Self> {
        Ok(Self)
    }

    pub fn exited(&self, _: Option<std::time::Duration>) -> bool {
        true
    }
}
