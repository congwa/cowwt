//! cowwt 核心库。
//!
//! 设计原则：写时复制只是加速手段，结果的正确性始终由 git 自己收口。
//! 任何一步加速失败，都会清场并退回原生检出，不影响用户的命令。

pub mod config;
pub mod fs;
pub mod git;
pub mod interrupt;
pub mod lock;
pub mod ops;
pub mod pattern;
pub mod relocate;
pub mod ui;
