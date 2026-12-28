//! 与 git 打交道的部分：命令封装、参数解析、索引接管。

pub mod args;
pub mod cmd;
pub mod filters;
pub mod hooks;
pub mod index;
pub mod repo;
pub mod tracked;

pub use cmd::Git;
pub use repo::{Repo, Worktree};
