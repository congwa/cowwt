//! 中断处理：收到 Ctrl+C 或终止信号时只置标记，由编排层在安全点回滚。

use cowwt_git_shim::lang::pick;
use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// 被信号中断时的退出码（128 + SIGINT）。
pub const EXIT_CODE: i32 = 130;

pub fn requested() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

/// 若已请求中断则返回错误，供长流程在各阶段之间检查。
pub fn check() -> anyhow::Result<()> {
    anyhow::ensure!(!requested(), pick("操作被中断", "interrupted"));
    Ok(())
}

#[cfg(unix)]
pub fn install() {
    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: 处理函数只写一个原子变量，属于异步信号安全操作。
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
