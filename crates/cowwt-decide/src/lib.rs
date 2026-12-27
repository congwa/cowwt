//! 选来源、能不能切换热基线、能不能清理旧代：cowwt 的全部决定都在这里。
//!
//! 这里只有计算。声明为 `no_std` 后，读写文件、启动进程、取当前时间的代码编译不过，
//! 所以每一条决定都能脱离磁盘穷举验证，见 `tests/`。
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod choose;
mod facts;
pub mod protocol;
mod rank;

pub use choose::{
    decide, shortfall, Decision, Held, Reason, Refusal, Shortfall, Step, LOOK_AT_ONCE,
};
pub use facts::{
    Cache, Facts, Fit, Identity, Intent, Kind, Matching, Object, Source, State, Status, Storage,
    Time, EARLIEST,
};
pub use rank::Rule;
