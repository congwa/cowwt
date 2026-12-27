//! 自适应并发：以实测吞吐决定线程数，没有收益就不加。

use super::quota::{self, Slot};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 每隔这么久比较一次吞吐。
const TICK: Duration = Duration::from_millis(200);
/// 增加一个线程至少要带来这么多提升，否则退回。
const WORTH_IT: f64 = 1.2;
/// 单进程的线程上限。
const MAX_THREADS: usize = 4;
/// 一次领取的条目数，避免线程为极小的任务反复争抢队列。
const CHUNK: usize = 16;

static JOBS: AtomicUsize = AtomicUsize::new(0);
static EAGER: AtomicBool = AtomicBool::new(false);

/// 工作的类型决定瓶颈在哪里，也就决定了线程上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// 克隆、改名、改元数据：受文件系统元数据锁限制。
    Metadata,
    /// 读取与比较内容、查询状态。
    Read,
}

/// 配置里的 `jobs`；0 表示自动。
pub fn set_jobs(n: usize) {
    JOBS.store(n, Ordering::Relaxed);
}

/// 前台操作通常在几次比较之内就结束，逐级试探来不及见效，因此直接用满上限。
/// 上限本身仍受跨进程配额约束。
pub fn set_eager(on: bool) {
    EAGER.store(on, Ordering::Relaxed);
}

fn cap(channel: Channel) -> usize {
    let auto = match channel {
        // 实测 2 个线程以上没有更快，多出的处理器时间全是锁争用。
        Channel::Metadata if cfg!(target_os = "macos") => 2,
        _ => MAX_THREADS,
    };
    let limit = match JOBS.load(Ordering::Relaxed) {
        0 => auto,
        n => n,
    };
    limit.min(quota::total()).max(1)
}

struct State<T, R> {
    queue: Vec<T>,
    results: Vec<R>,
    active: usize,
    error: Option<anyhow::Error>,
    stopped: bool,
}

struct Shared<T, R> {
    state: Mutex<State<T, R>>,
    wake: Condvar,
    /// 编号不小于它的线程应当退出。
    allowed: AtomicUsize,
    done: AtomicUsize,
}

impl<T, R> Shared<T, R> {
    fn lock(&self) -> MutexGuard<'_, State<T, R>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 领取一项；全部完成或已停止时返回 `None`。
    fn take(&self) -> Option<T> {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return None;
            }
            if let Some(item) = state.queue.pop() {
                state.active += 1;
                return Some(item);
            }
            if state.active == 0 {
                return None;
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn finish(&self, more: Vec<T>, result: Result<R>) {
        let mut state = self.lock();
        state.active -= 1;
        state.queue.extend(more);
        match result {
            Ok(r) => state.results.push(r),
            Err(e) => {
                state.stopped = true;
                state.error.get_or_insert(e);
            }
        }
        drop(state);
        self.done.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_all();
    }
}

/// 线程因断言失败而退出时唤醒其他线程，否则它们会一直等下去。
struct StopOnPanic<'a, T, R>(&'a Shared<T, R>);

impl<T, R> Drop for StopOnPanic<'_, T, R> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().stopped = true;
            self.0.wake.notify_all();
        }
    }
}

/// 逐项处理；`after` 在每项之后调用，返回 `false` 时退出。
fn work_on<T, R>(
    shared: &Shared<T, R>,
    me: usize,
    work: &(impl Fn(T, &mut Vec<T>) -> Result<R> + Sync),
    mut after: impl FnMut() -> bool,
) {
    let _guard = StopOnPanic(shared);
    while me < shared.allowed.load(Ordering::Relaxed) {
        let Some(item) = shared.take() else {
            return;
        };
        let mut more = Vec::new();
        let result = crate::interrupt::check().and_then(|()| work(item, &mut more));
        shared.finish(more, result);
        if !after() {
            return;
        }
    }
}

/// 处理 `seed` 以及处理过程中新增的条目，结果的顺序不固定。
pub fn walk<T: Send, R: Send>(
    channel: Channel,
    seed: Vec<T>,
    work: impl Fn(T, &mut Vec<T>) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let cap = cap(channel);
    let shared = Shared {
        state: Mutex::new(State {
            queue: seed,
            results: Vec::new(),
            active: 0,
            error: None,
            stopped: false,
        }),
        wake: Condvar::new(),
        allowed: AtomicUsize::new(1),
        done: AtomicUsize::new(0),
    };
    // 拿不到名额也以单线程继续，不阻塞。
    let _own = (!quota::seated()).then(quota::slot);
    std::thread::scope(|scope| {
        let (shared, work) = (&shared, &work);
        let mut level = 1;
        let mut settled = cap == 1;
        let mut previous = 0.0;
        let mut since = Instant::now();
        let mut counted = 0;
        let spawn = |level: &mut usize| -> bool {
            if quota::is_wanted() {
                return false;
            }
            let Some(slot) = quota::slot() else {
                return false;
            };
            let me = *level;
            *level += 1;
            shared.allowed.store(*level, Ordering::Relaxed);
            scope.spawn(move || {
                let _slot: Slot = slot;
                let mut checked = Instant::now();
                work_on(shared, me, work, || {
                    if checked.elapsed() < quota::RETRY {
                        return true;
                    }
                    checked = Instant::now();
                    !quota::is_wanted()
                });
            });
            true
        };
        let pending = || shared.lock().queue.len();
        let mut adjust = || {
            quota::retry_seat();
            if settled {
                return;
            }
            if EAGER.load(Ordering::Relaxed) {
                // 目录遍历一开始只有根目录，等到确实有多项可做时再增加线程。
                if pending() > level {
                    settled = !spawn(&mut level) || level == cap;
                }
                return;
            }
            let elapsed = since.elapsed();
            if elapsed < TICK {
                return;
            }
            let done = shared.done.load(Ordering::Relaxed);
            let rate = (done - counted) as f64 / elapsed.as_secs_f64();
            if level > 1 && rate < previous * WORTH_IT {
                level -= 1;
                shared.allowed.store(level, Ordering::Relaxed);
                settled = true;
            } else {
                settled = level == cap || pending() == 0 || !spawn(&mut level);
            }
            previous = rate;
            counted = done;
            since = Instant::now();
        };
        work_on(shared, 0, work, || {
            adjust();
            true
        });
    });
    let state = shared
        .state
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    match state.error {
        Some(e) => Err(e),
        None => Ok(state.results),
    }
}

/// 逐项处理，结果与输入顺序一致。
pub fn map<T: Send, R: Send>(
    channel: Channel,
    items: Vec<T>,
    work: impl Fn(T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let mut chunks = Vec::with_capacity(items.len() / CHUNK + 1);
    let mut items = items.into_iter();
    loop {
        let chunk: Vec<T> = items.by_ref().take(CHUNK).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push((chunks.len(), chunk));
    }
    // 队列从尾部取，反转后大致按输入顺序处理。
    chunks.reverse();
    let mut parts = walk(channel, chunks, |(at, chunk), _| {
        let mut out = Vec::with_capacity(chunk.len());
        for item in chunk {
            out.push(work(item)?);
        }
        Ok((at, out))
    })?;
    parts.sort_unstable_by_key(|(at, _)| *at);
    Ok(parts.into_iter().flat_map(|(_, part)| part).collect())
}

/// 同 [`map`]，不需要结果。
pub fn each<T: Send>(
    channel: Channel,
    items: Vec<T>,
    work: impl Fn(T) -> Result<()> + Sync,
) -> Result<()> {
    map(channel, items, work).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_order_and_reports_errors() {
        let out = map(Channel::Read, (0..1000).collect(), |i: i32| Ok(i * 2)).unwrap();
        assert_eq!(out, (0..1000).map(|i| i * 2).collect::<Vec<_>>());
        let failed = map(Channel::Read, (0..1000).collect(), |i: i32| {
            anyhow::ensure!(i != 500, "五百");
            Ok(i)
        });
        assert_eq!(failed.unwrap_err().to_string(), "五百");
        assert!(map(Channel::Read, Vec::<u8>::new(), Ok).unwrap().is_empty());
    }

    #[test]
    fn walks_items_discovered_on_the_way() {
        let seen = walk(Channel::Read, vec![1u32], |n, more| {
            if n < 512 {
                more.extend([n * 2, n * 2 + 1]);
            }
            Ok(n)
        });
        let mut seen = seen.unwrap();
        seen.sort_unstable();
        assert_eq!(seen, (1..1024).collect::<Vec<_>>());
    }
}
