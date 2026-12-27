//! 资源调度：自适应并发、后台优先级与跨进程配额。

pub mod governor;
pub mod priority;
pub mod quota;

pub use governor::{each, map, set_eager, set_jobs, walk, Channel};
