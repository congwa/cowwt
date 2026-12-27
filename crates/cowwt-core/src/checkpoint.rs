//! 测试用暂停点：让测试进程在确定的时刻插入并发修改，或强制终止 cowwt。
//!
//! 只在 `checkpoints` 编译特性下存在，发布构建里是空函数。

/// 到达名为 `name` 的位置。目录 `COWWT_CHECKPOINT_DIR` 中存在 `<name>.hold` 时，
/// 写下 `<name>.reached` 并停住，直到 `<name>.hold` 被删除。
#[cfg(feature = "checkpoints")]
pub fn reach(name: &str) {
    let Some(dir) = std::env::var_os("COWWT_CHECKPOINT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    let hold = dir.join(format!("{name}.hold"));
    if !hold.exists() {
        return;
    }
    let _ = std::fs::write(dir.join(format!("{name}.reached")), b"");
    while hold.exists() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[cfg(not(feature = "checkpoints"))]
#[inline(always)]
pub fn reach(_name: &str) {}
