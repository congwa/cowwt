//! 跨进程配额，用 `~/.cowwt/run/` 下的文件锁实现。进程退出时系统自动释放，不会残留。

use crate::lock::{is_held, Attempt, FileLock, Patience, Share};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 等待前台操作结束时两次检查的间隔。
const YIELD_POLL: Duration = Duration::from_millis(50);
/// 重新争取名额、检查是否要让出线程的间隔。
pub const RETRY: Duration = Duration::from_millis(10);

fn run_dir() -> PathBuf {
    crate::config::home().join("run")
}

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// 本机全部 cowwt 进程合计可用的工作线程数。
pub fn total() -> usize {
    (cpus() / 2).max(1)
}

/// 一个工作线程名额，释放即归还。
pub struct Slot(#[allow(dead_code)] Option<FileLock>);

/// 取一个名额；全部被占用时返回 `None`。
/// 数据目录不可写时无从协调，此时不限制，只受单进程上限约束。
pub fn slot() -> Option<Slot> {
    let dir = run_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return Some(Slot(None));
    }
    (0..total())
        .find_map(|i| exclusive(&dir.join(format!("slot-{i}.lock"))))
        .map(|lock| Slot(Some(lock)))
}

/// 立即独占。打不开的只影响快慢，与被占用一样当作没有取得。
fn exclusive(path: &Path) -> Option<FileLock> {
    match FileLock::lock(path, Share::Exclusive, Patience::None) {
        Attempt::Taken(lock) => Some(lock),
        Attempt::Busy | Attempt::Unopenable(_) => None,
    }
}

/// 主线程的名额。整个操作期间一直占着，否则串行的部分不会计入合计。
struct Seat {
    slot: Option<Slot>,
    /// 名额已满时持有，请其他进程让出多余的线程。同时只有一个进程能持有。
    wanted: Option<FileLock>,
    tried: Instant,
}

static SEAT: Mutex<Option<Seat>> = Mutex::new(None);

fn seat() -> MutexGuard<'static, Option<Seat>> {
    SEAT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wanted_file() -> PathBuf {
    run_dir().join("wanted.lock")
}

impl Seat {
    fn acquire(&mut self) {
        self.tried = Instant::now();
        self.slot = slot();
        if self.slot.is_some() {
            self.wanted = None;
        } else if self.wanted.is_none() {
            self.wanted = exclusive(&wanted_file());
        }
    }
}

/// 为主线程占一个名额。占不到也继续，之后由 [`retry_seat`] 补上。
fn sit() {
    let mut me = Seat {
        slot: None,
        wanted: None,
        tried: Instant::now(),
    };
    me.acquire();
    *seat() = Some(me);
}

fn stand() {
    *seat() = None;
}

/// 主线程已经占有或正在等待名额。
pub fn seated() -> bool {
    seat().is_some()
}

/// 还没有名额时隔一会儿再试一次。
pub fn retry_seat() {
    if let Some(me) = seat().as_mut() {
        if me.slot.is_none() && me.tried.elapsed() >= RETRY {
            me.acquire();
        }
    }
}

/// 有进程连一个名额都没有，多余的线程应当退出。
pub fn is_wanted() -> bool {
    is_held(&wanted_file())
}

/// 前台操作进行中的标记，持有期间后台去重会暂停。
pub struct Foreground(#[allow(dead_code)] Option<FileLock>);

impl Drop for Foreground {
    fn drop(&mut self) {
        stand();
    }
}

pub fn foreground() -> Foreground {
    // 后台检查时会极短暂地占用这把锁，因此要稍等片刻而不是试一次就放弃。
    let limit = Duration::from_millis(200);
    let path = run_dir().join("foreground.lock");
    let mark = match FileLock::lock(&path, Share::Shared, Patience::UpTo(limit)) {
        Attempt::Taken(lock) => Some(lock),
        // 少了标记只是后台去重不会让路。
        Attempt::Busy | Attempt::Unopenable(_) => None,
    };
    sit();
    Foreground(mark)
}

/// 有前台操作正在运行时等它结束，等待期间让出名额。
pub fn yield_to_foreground() -> Result<()> {
    let path = run_dir().join("foreground.lock");
    // 锁文件不存在说明还没有过前台操作。
    // 打不开标记文件（主目录只读、文件属于别的用户）不等于有前台操作，此时不等待。
    while matches!(
        FileLock::existing(&path, Share::Exclusive),
        Some(Attempt::Busy)
    ) {
        stand();
        crate::interrupt::check()?;
        std::thread::sleep(YIELD_POLL);
    }
    if !seated() {
        sit();
    }
    crate::interrupt::check()
}

/// 每个卷同时只允许一个去重进程；`on_wait` 在需要等待时调用一次。
pub fn compact_turn(volume: u64, on_wait: impl FnOnce()) -> Result<Option<FileLock>> {
    let path = run_dir().join(format!("compact-{volume:x}.lock"));
    if std::fs::create_dir_all(run_dir()).is_err() {
        return Ok(None);
    }
    // 锁文件打不开（主目录只读、文件属于别的用户）时同样无从协调，不排队。
    let mut told = Some(on_wait);
    loop {
        match FileLock::lock(&path, Share::Exclusive, Patience::None) {
            Attempt::Taken(lock) => return Ok(Some(lock)),
            Attempt::Busy => {}
            Attempt::Unopenable(_) => return Ok(None),
        }
        if let Some(tell) = told.take() {
            tell();
        }
        crate::interrupt::check()?;
        std::thread::sleep(YIELD_POLL);
    }
}
