//! TypeScript 的增量记录。
//!
//! 它记着输出文件已经写好，之后不再核对它们还在不在。放在 `node_modules` 里的记录会被带入，输出
//! 目录却不会，`tsc` 便什么都不生成，还报告成功。去掉记录只是多做一次完整的检查。

use super::{Cache, Relocator};
use crate::config::Relocate;
use crate::facts::cache::slashed;
use crate::facts::installed::is_modules;
use anyhow::Result;
use std::ffi::OsStr;
use std::path::Path;

pub struct TypeChecks;

const RECORD: &str = "tsbuildinfo";

/// 包自己带着的不算：它们在各自的包里，不在以点开头的目录里。
fn is_record(rel: &Path) -> bool {
    let name = rel.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let mut above = rel.parent().into_iter().flat_map(Path::components);
    let is_own = above.next().is_none_or(|top| {
        let top = top.as_os_str().to_string_lossy();
        top.starts_with('.') && top != ".pnpm"
    });
    name.contains(RECORD) && is_own
}

impl Relocator for TypeChecks {
    fn enabled(&self, _: &Relocate) -> bool {
        true
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        if !is_modules(&slashed(cache.rel)) {
            return Ok(0);
        }
        let mut removed = 0;
        for rel in cache.scan.files.iter().filter(|rel| is_record(rel)) {
            cache.remove(rel)?;
            removed += 1;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_inside_packages_are_theirs() {
        for (path, wanted) in [
            (".tmp/tsconfig.app.tsbuildinfo", true),
            (".cache/ts/tsbuildinfo.json", true),
            ("x.tsbuildinfo", true),
            ("lib/dist/x.tsbuildinfo", false),
            (".pnpm/a@1/node_modules/a/x.tsbuildinfo", false),
            (".cache/other.json", false),
        ] {
            assert_eq!(is_record(Path::new(path)), wanted, "{path}");
        }
    }
}
