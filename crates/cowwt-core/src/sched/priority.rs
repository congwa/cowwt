//! 后台优先级：让去重与基线刷新把处理器和磁盘让给用户正在做的事。

/// 以后台优先级执行 `f`，它启动的线程与子进程同样如此。
pub fn background<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    imp::background(f)
}

/// 暂时恢复普通优先级，用于持有别人正在等待的锁期间。
pub struct Normal(#[allow(dead_code)] imp::Restore);

pub fn normal() -> Normal {
    Normal(imp::normal())
}

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    const PRIO_DARWIN_PROCESS: libc::c_int = 4;
    const PRIO_DARWIN_BG: libc::c_int = 0x1000;
    static BACKGROUND: AtomicBool = AtomicBool::new(false);

    fn set(on: bool) {
        // SAFETY: 只改变本进程的调度类别，不涉及内存。失败时保持原优先级即可。
        unsafe {
            libc::setpriority(PRIO_DARWIN_PROCESS, 0, if on { PRIO_DARWIN_BG } else { 0 });
        }
    }

    pub fn background<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        BACKGROUND.store(true, Ordering::Relaxed);
        set(true);
        let out = f();
        BACKGROUND.store(false, Ordering::Relaxed);
        set(false);
        out
    }

    pub struct Restore;

    pub fn normal() -> Restore {
        if BACKGROUND.load(Ordering::Relaxed) {
            set(false);
        }
        Restore
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            if BACKGROUND.load(Ordering::Relaxed) {
                set(true);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    /// Linux 的优先级属于线程，并由新线程和子进程继承；普通用户调低后不能再调回，
    /// 因此在专门的线程里执行，结束后调用方仍是原来的优先级。
    pub fn background<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        const NICE: libc::c_int = 10;
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_IDLE: libc::c_int = 3 << 13;
        std::thread::scope(|s| {
            s.spawn(|| {
                // SAFETY: 只改变当前线程的调度参数，不涉及内存。失败时保持原优先级即可。
                unsafe {
                    libc::setpriority(libc::PRIO_PROCESS, 0, NICE);
                    libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_IDLE);
                }
                f()
            })
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
        })
    }

    /// Linux 原地去重，不需要持有别人会等待的锁。
    pub struct Restore;

    pub fn normal() -> Restore {
        Restore
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, PROCESS_MODE_BACKGROUND_BEGIN,
        PROCESS_MODE_BACKGROUND_END,
    };

    pub fn background<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        // SAFETY: 只改变本进程的调度类别，不涉及内存。失败时保持原优先级即可。
        unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) };
        let out = f();
        // SAFETY: 同上，与开始配对。
        unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_END) };
        out
    }

    /// Windows 原地去重，不需要持有别人会等待的锁。
    pub struct Restore;

    pub fn normal() -> Restore {
        Restore
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    pub fn background<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        f()
    }

    pub struct Restore;

    pub fn normal() -> Restore {
        Restore
    }
}
