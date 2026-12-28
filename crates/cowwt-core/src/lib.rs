//! cowwt 核心库。
//!
//! 设计原则：写时复制只是加速手段，结果的正确性始终由 git 自己收口。
//! 任何一步加速失败，都只丢弃自己的暂存区并退回原生检出，不影响用户的命令。
//!
//! 所有写操作遵守四条不变量：
//! 1. 证据先于信任：只有核对过内容的文件才写进索引（`evidence`）。
//! 2. 私有区准备，禁止覆盖地安装（`txn`）。
//! 3. 先移出路径，再判定，最后删除；判断不了就保留（`txn`、`share`）。
//! 4. 按需付费：不重复读取没变过的内容，后台工作让位给前台（`evidence`、`sched`）。

mod capture;
pub mod checkpoint;
pub mod commit;
mod compose;
pub mod config;
pub mod evidence;
pub mod facts;
pub mod fs;
pub mod git;
pub mod interrupt;
pub mod lock;
pub mod ops;
pub mod origin;
pub mod pattern;
pub mod relocate;
pub mod repos;
pub mod sched;
pub mod share;
pub mod txn;
pub mod ui;
