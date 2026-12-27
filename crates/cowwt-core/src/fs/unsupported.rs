//! 没有写时复制实现的平台：始终报告不支持，由上层走安全降级。

use std::io;
use std::path::Path;

pub const MECHANISM: &str = "none";

pub fn clone_file(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn clone_handle(_src: &std::fs::File, _dst: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn clone_dir(_src: &Path, _dst: &Path) -> Option<io::Result<()>> {
    None
}

pub fn filesystem_name(_path: &Path) -> Option<String> {
    None
}
