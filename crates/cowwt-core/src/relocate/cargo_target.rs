//! Rust `target/`。
//!
//! cargo 的指纹使用相对路径，搬家后仍判定为最新，这正是增量编译得以保留的原因。
//! 但编译时读取过 `CARGO_MANIFEST_DIR` 等变量的单元，产物里固化了源工作区路径，
//! 继续使用会让测试去读写源目录，必须让这些单元重新编译。

use super::{Cache, Move, Relocator};
use crate::config::Relocate;
use crate::fs::{remove_any, rewrite_preserving};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub struct CargoTarget;

const ENV_DEP: &str = "# env-dep:";
/// 构建脚本运行目录的标志文件。cargo 用它换算旧的 OUT_DIR，因此内容要保持原样。
const ROOT_OUTPUT: &str = "root-output";

impl Relocator for CargoTarget {
    fn enabled(&self, cfg: &Relocate) -> bool {
        cfg.cargo_target
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        if !cache
            .scan
            .files
            .iter()
            .any(|p| p == Path::new(".rustc_info.json"))
        {
            return Ok(0);
        }
        let target_only = cache.mv.eraser(cache.rel);
        let legacy = legacy_fingerprints(cache);
        let mut stale: BTreeSet<PathBuf> = BTreeSet::new();
        let mut changed = 0;

        for rel in &cache.scan.files {
            if rel.extension() != Some(OsStr::new("d")) {
                continue;
            }
            let Some(text) = cache.text(rel) else {
                continue;
            };
            let Some(new) = cache.mv.rewrite(&text) else {
                continue;
            };
            if bakes_in_source_path(&String::from_utf8_lossy(&text), cache.mv, &target_only) {
                stale.extend(unit_fingerprint(rel, &legacy));
            }
            rewrite_preserving(&cache.dst.join(rel), &new)?;
            changed += 1;
        }

        for (marker, generated) in script_runs(cache) {
            let (n, dirty) = relocate_script_output(cache, marker, &generated, &target_only)?;
            changed += n;
            if dirty {
                stale.extend(script_fingerprint(marker, &legacy));
            }
        }

        for rel in &stale {
            remove_any(&cache.dst.join(rel))?;
        }
        Ok(changed + stale.len())
    }
}

/// 该单元的产物是否固化了源工作区路径。
fn bakes_in_source_path(dep_info: &str, all: &Move, target_only: &Move) -> bool {
    let external = is_external(dep_info, all);
    dep_info
        .lines()
        .filter_map(|l| l.strip_prefix(ENV_DEP)?.split_once('='))
        .any(|(_, value)| {
            let value = value.as_bytes();
            // 第三方 crate 只会通过 OUT_DIR 引入生成的代码，内容已编译进去，无需重编。
            all.mentioned_in(value) && !(external && target_only.mentioned_in(value))
        })
}

/// 首个源文件是否来自工作区以外（例如 registry）。
fn is_external(dep_info: &str, all: &Move) -> bool {
    dep_info
        .lines()
        .filter_map(|l| l.strip_suffix(':'))
        .map(Path::new)
        .find(|p| p.extension() == Some(OsStr::new("rs")))
        .is_some_and(|p| p.is_absolute() && all.retarget(p).is_none())
}

/// 旧布局 `<profile>/.fingerprint/<包名>-<哈希>/`，以（profile 目录, 哈希）为键。
fn legacy_fingerprints(cache: &Cache) -> HashMap<(PathBuf, String), PathBuf> {
    cache
        .scan
        .dirs
        .iter()
        .filter(|d| d.parent().and_then(Path::file_name) == Some(OsStr::new(".fingerprint")))
        .filter_map(|d| {
            let profile = d.parent()?.parent()?.to_path_buf();
            Some(((profile, hash_suffix(d)?), d.clone()))
        })
        .collect()
}

fn hash_suffix(path: &Path) -> Option<String> {
    let stem = path.file_name()?.to_str()?;
    let stem = stem.strip_suffix(".d").unwrap_or(stem);
    Some(stem.rsplit_once('-')?.1.to_owned())
}

/// 编译单元的 dep-info 对应的指纹目录。
fn unit_fingerprint(
    dep_info: &Path,
    legacy: &HashMap<(PathBuf, String), PathBuf>,
) -> Option<PathBuf> {
    let dir = dep_info.parent()?;
    // 新布局：build/<包名>/<哈希>/{out,fingerprint}
    if dir.file_name() == Some(OsStr::new("out")) {
        return Some(dir.with_file_name("fingerprint"));
    }
    // 旧布局：<profile>/{deps,examples}/<crate>-<哈希>.d 与 <profile>/build/<包名>-<哈希>/*.d
    let profile = match dir.file_name()?.to_str()? {
        "deps" | "examples" => dir.parent()?,
        _ => dir.parent()?.parent()?,
    };
    let hash = hash_suffix(dep_info).or_else(|| hash_suffix(dir))?;
    legacy.get(&(profile.to_path_buf(), hash)).cloned()
}

/// 构建脚本运行结果对应的指纹目录。
fn script_fingerprint(
    marker: &Path,
    legacy: &HashMap<(PathBuf, String), PathBuf>,
) -> Option<PathBuf> {
    let dir = marker.parent()?;
    if dir.file_name() == Some(OsStr::new("run")) {
        return Some(dir.with_file_name("fingerprint"));
    }
    let profile = dir.parent()?.parent()?.to_path_buf();
    legacy.get(&(profile, hash_suffix(dir)?)).cloned()
}

/// 每次构建脚本运行的标志文件，以及它生成的文件。
fn script_runs<'a>(cache: &'a Cache) -> Vec<(&'a Path, Vec<&'a Path>)> {
    let mut runs: Vec<(&Path, Vec<&Path>)> = Vec::new();
    let mut by_out_dir = HashMap::new();
    for marker in &cache.scan.files {
        if marker.file_name() != Some(OsStr::new(ROOT_OUTPUT)) {
            continue;
        }
        let dir = marker.parent().unwrap_or(Path::new(""));
        let out_dir = if dir.file_name() == Some(OsStr::new("run")) {
            dir.with_file_name("out")
        } else {
            dir.join("out")
        };
        by_out_dir.insert(out_dir, runs.len());
        runs.push((marker, Vec::new()));
    }
    for file in &cache.scan.files {
        if let Some(&i) = file.ancestors().skip(1).find_map(|d| by_out_dir.get(d)) {
            runs[i].1.push(file);
        }
    }
    runs
}

/// 处理构建脚本生成的文件，返回（改写数, 是否引用了源码目录而需要重新运行）。
fn relocate_script_output(
    cache: &Cache,
    marker: &Path,
    generated: &[&Path],
    target_only: &Move,
) -> Result<(usize, bool)> {
    // 抹去指向 target 自身的路径后，剩下的才是真正引用源码目录的。
    let refers_to_source = |text: &[u8]| {
        let rest = target_only.rewrite(text);
        cache.mv.mentioned_in(rest.as_deref().unwrap_or(text))
    };
    let mut dirty = ["stdout", "output"].iter().any(|name| {
        cache
            .text(&marker.with_file_name(name))
            .is_some_and(|t| refers_to_source(&t))
    });
    let mut changed = 0;
    for rel in generated {
        let Some(text) = cache.text(rel) else {
            continue;
        };
        if let Some(new) = cache.mv.rewrite(&text) {
            dirty |= refers_to_source(&text);
            rewrite_preserving(&cache.dst.join(rel), &new)?;
            changed += 1;
        }
    }
    Ok((changed, dirty))
}

#[cfg(test)]
mod tests {
    use super::super::native;
    use super::*;

    fn moves() -> (Move, Move) {
        let all = Move::new(Path::new(&native("/old")), Path::new(&native("/new")));
        let target = all.eraser(Path::new("target"));
        (all, target)
    }

    #[test]
    fn detects_units_that_bake_in_the_source_path() {
        let (all, target) = moves();
        let member = format!(
            "x: src/lib.rs\n\nsrc/lib.rs:\n\n# env-dep:CARGO_MANIFEST_DIR={}\n",
            native("/old/lib")
        );
        assert!(bakes_in_source_path(&member, &all, &target));
        let external = format!(
            "x: {lib}\n\n{lib}:\n\n# env-dep:OUT_DIR={}\n",
            native("/old/target/debug/build/a/out"),
            lib = native("/h/.cargo/registry/src/a/lib.rs"),
        );
        assert!(!bakes_in_source_path(&external, &all, &target));
        let clean = format!(
            "{}: src/lib.rs\n\nsrc/lib.rs:\n\n# env-dep:CARGO_PKG_NAME=lib\n",
            native("/old/target/x")
        );
        assert!(!bakes_in_source_path(&clean, &all, &target));
    }

    #[test]
    fn maps_units_to_fingerprints_in_both_layouts() {
        let mut legacy = HashMap::new();
        let dir = PathBuf::from("debug/.fingerprint/my-lib-0a1b");
        legacy.insert((PathBuf::from("debug"), "0a1b".to_owned()), dir.clone());
        for d in [
            "debug/deps/my_lib-0a1b.d",
            "debug/build/my-lib-0a1b/build_script_build.d",
        ] {
            assert_eq!(
                unit_fingerprint(Path::new(d), &legacy),
                Some(dir.clone()),
                "{d}"
            );
        }
        assert_eq!(
            unit_fingerprint(
                Path::new("debug/build/my-lib/0a1b/out/my_lib-0a1b.d"),
                &legacy
            ),
            Some("debug/build/my-lib/0a1b/fingerprint".into())
        );
    }
}
