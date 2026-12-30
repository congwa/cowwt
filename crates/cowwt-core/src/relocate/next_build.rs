//! Next.js 的 `.next`：开发与构建用的缓存照常带入，正式构建的结果不带。
//!
//! `next start` 只看有没有构建号，不核对它是不是由现在的源码构建的，带过去就会运行来源那边的
//! 页面。环境变量也会写进构建结果，所以源码相同也说明不了什么。去掉构建号之后，它会照常提示
//! 先构建，与刚检出的工作区相同。

use super::{Cache, Relocator};
use crate::config::Relocate;
use anyhow::Result;
use std::ffi::OsStr;
use std::path::Path;

pub struct NextBuild;

const DIR: &str = ".next";
const BUILD_ID: &str = "BUILD_ID";

impl Relocator for NextBuild {
    fn enabled(&self, _: &Relocate) -> bool {
        true
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        if cache.rel.file_name() != Some(OsStr::new(DIR)) {
            return Ok(0);
        }
        // 独立部署用的副本（`standalone`）里还有一份。
        let is_id = |rel: &&std::path::PathBuf| {
            let dir = rel.parent().unwrap_or(Path::new(""));
            rel.file_name() == Some(OsStr::new(BUILD_ID))
                && (dir == Path::new("") || dir.file_name() == Some(OsStr::new(DIR)))
        };
        let mut removed = 0;
        for rel in cache.scan.files.iter().filter(is_id) {
            cache.remove(rel)?;
            removed += 1;
        }
        Ok(removed)
    }
}
