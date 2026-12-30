//! Rust `target/`。
//!
//! cargo 的指纹使用相对路径，搬家后仍判定为最新，这正是增量编译得以保留的原因。
//! 但编译时读取过 `CARGO_MANIFEST_DIR` 等变量的单元，产物里固化了源工作区路径，
//! 继续使用会让测试去读写源目录，必须让这些单元重新编译。
//!
//! dep-info 只记得编译器自己读取的变量。过程宏读到的路径、要加载的动态库在哪里，都只写在产物里，
//! 所以另外查看产物，见 [`super::binary`]。直接用到源工作区的程序同时删掉，以免不经过 cargo 运行。

use super::binary::{find_all, Reader};
use super::{Cache, Move, Relocator};
use crate::config::Relocate;
use crate::fs::Kind;
use crate::sched::{self, Channel};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};

pub struct CargoTarget;

const ENV_DEP: &str = "# env-dep:";
/// 构建脚本运行目录的标志文件。cargo 用它换算旧的 OUT_DIR，因此内容要保持原样。
const ROOT_OUTPUT: &str = "root-output";
/// 编译好的构建脚本的 crate 名总是以此开头。
const SCRIPT_CRATE: &str = "build_script_";
/// 编译器写进元数据的文件名以此结尾；写进常量的字符串则不是。它不会出现在 UTF-8 文本里。
const END_OF_NAME: u8 = 0xc1;

impl Relocator for CargoTarget {
    fn enabled(&self, cfg: &Relocate) -> bool {
        cfg.cargo_target
    }

    fn tells<'a>(&self, cache: &Cache<'a>) -> Vec<&'a PathBuf> {
        if !is_ours(cache) {
            return Vec::new();
        }
        let files = cache.scan.files.iter().filter(|rel| {
            // 构建脚本的输出目录，以及 `<profile>/<程序>.d`。
            let is_top = rel.components().count() <= 3 && rel.extension() == Some(OsStr::new("d"));
            is_top || rel.file_name() == Some(OsStr::new(ROOT_OUTPUT))
        });
        files.collect()
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        if !is_ours(cache) {
            return Ok(0);
        }
        let units: Vec<(&Path, Vec<u8>)> = cache
            .scan
            .files
            .iter()
            .filter(|rel| rel.extension() == Some(OsStr::new("d")))
            .filter_map(|rel| Some((rel.as_path(), cache.text(rel)?)))
            .collect();
        // 只有某几次构建用过的写法，记在那几个单元自己的 dep-info 里。
        let mut mv = cache.mv.clone();
        mv.learn(units.iter().map(|(_, text)| own_paths(text)));
        let cache = &Cache { mv: &mv, ..*cache };

        let target_only = cache.mv.eraser(cache.rel);
        let legacy = legacy_fingerprints(cache);
        let mut stale: BTreeSet<PathBuf> = BTreeSet::new();
        let mut doomed: BTreeSet<PathBuf> = BTreeSet::new();
        let mut changed = 0;

        // 工作区自己的单元，以及其中有构建脚本的包。
        let mut outputs: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        let mut scripted: HashSet<PathBuf> = HashSet::new();
        for (rel, text) in &units {
            let Some(new) = cache.mv.rewrite(text) else {
                continue;
            };
            let text = String::from_utf8_lossy(text);
            let fingerprint = unit_fingerprint(rel, &legacy);
            if bakes_in_source_path(&text, cache.mv, &target_only) {
                stale.extend(fingerprint.clone());
            }
            if fingerprint.is_some() && !is_external(&text, cache.mv) {
                let made = made_by(&text, cache).into_iter();
                outputs.extend(made.map(|at| (at, fingerprint.clone())));
                let name = rel.file_name().and_then(OsStr::to_str).unwrap_or_default();
                if name.starts_with(SCRIPT_CRATE) {
                    scripted.extend(script_package(rel));
                }
            }
            cache.write(rel, &new)?;
            changed += 1;
        }

        let runs = script_runs(cache);
        for (marker, generated) in &runs {
            let (n, dirty) = relocate_script_output(cache, marker, generated, &target_only)?;
            changed += n;
            // 构建脚本也可能把文件生成在源码目录里。它们没有带过来，cargo 却以为都在。
            let is_missing = cache.mv.leaves_behind
                && script_package(marker).is_some_and(|package| scripted.contains(&package));
            if dirty || is_missing {
                stale.extend(script_fingerprint(marker, &legacy));
            }
        }

        // 放在外层供人直接运行的程序，与单元目录里的是同一份。
        let known: HashSet<PathBuf> = outputs.iter().map(|(at, _)| at.clone()).collect();
        let programs = programs(cache);
        let copies = programs
            .iter()
            .filter(|at| is_final(at) && !known.contains(**at));
        outputs.extend(copies.map(|at| (at.to_path_buf(), None)));
        for (at, fingerprint) in baked(cache, outputs)? {
            stale.extend(fingerprint);
            if !matches!(
                at.extension().and_then(OsStr::to_str),
                Some("rlib" | "rmeta")
            ) {
                doomed.insert(at);
            }
        }
        if cfg!(target_os = "macos") {
            for at in linked_to_source(cache, &programs)? {
                let run = runs.iter().find(|(_, made)| made.contains(&at));
                stale.extend(match run {
                    Some((marker, _)) => script_fingerprint(marker, &legacy),
                    None => unit_fingerprint(at, &legacy),
                });
                doomed.insert(at.to_path_buf());
            }
        }

        for rel in stale.iter().chain(&doomed) {
            cache.remove(rel)?;
        }
        Ok(changed + stale.len() + doomed.len())
    }
}

fn is_ours(cache: &Cache) -> bool {
    let mut files = cache.scan.files.iter();
    files.any(|p| p == Path::new(".rustc_info.json"))
}

/// dep-info 里由 cargo 给出的路径：产物在哪里，以及读取过的变量。其余几乎都是第三方源码。
fn own_paths(dep_info: &[u8]) -> Vec<u8> {
    let mut lines = dep_info.split(|&b| b == b'\n');
    let mut out = lines.next().unwrap_or_default().to_vec();
    for line in lines.filter(|line| line.starts_with(ENV_DEP.as_bytes())) {
        out.push(b'\n');
        out.extend_from_slice(line);
    }
    out
}

/// 这个单元的产物，相对缓存目录。
fn made_by(dep_info: &str, cache: &Cache) -> Vec<PathBuf> {
    let lines = dep_info.lines().filter_map(|line| line.split_once(": "));
    let made = lines.filter_map(|(at, _)| {
        let at = at.replace("\\ ", " ");
        let at = cache.mv.within(Path::new(&at))?;
        let at = at.strip_prefix(cache.rel).ok()?.to_path_buf();
        (at.extension() != Some(OsStr::new("d"))).then_some(at)
    });
    made.collect()
}

/// 构建脚本或它的某次运行属于哪个包，以 build 目录里的位置表示。
fn script_package(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    let is_nested = ["out", "run"]
        .iter()
        .any(|n| dir.file_name() == Some(OsStr::new(n)));
    if is_nested {
        // 新布局：build/<包名>/<哈希>/{out,run}
        return Some(dir.parent()?.parent()?.to_path_buf());
    }
    // 旧布局：build/<包名>-<哈希>
    let name = dir.file_name()?.to_str()?.rsplit_once('-')?.0;
    Some(dir.with_file_name(name))
}

/// 可以运行或加载的文件。
fn programs<'a>(cache: &Cache<'a>) -> Vec<&'a Path> {
    let files = cache.scan.files.iter().zip(&cache.scan.ids);
    let found = files.filter(|(rel, id)| {
        let kind = rel.extension().and_then(OsStr::to_str);
        let is_library = matches!(kind, Some("dylib" | "so" | "dll" | "exe"));
        let is_plain = matches!(id.kind, Kind::File { .. }) && id.mode & 0o111 != 0;
        let is_kept = rel.components().any(|c| c.as_os_str() == "incremental");
        !is_kept && (is_library || (is_plain && !matches!(kind, Some("rlib" | "rmeta" | "o"))))
    });
    found.map(|(rel, _)| rel.as_path()).collect()
}

/// 位于 `<profile>/` 或 `<profile>/examples/`，而不在某个单元的目录里。
fn is_final(rel: &Path) -> bool {
    let above = rel.parent().into_iter().flat_map(Path::components);
    let mut above = above.map(|c| c.as_os_str());
    !above.any(|dir| dir == "deps" || dir == "build")
}

/// 这些产物里，哪些把源工作区的路径当作数据留着。
fn baked(
    cache: &Cache,
    outputs: Vec<(PathBuf, Option<PathBuf>)>,
) -> Result<Vec<(PathBuf, Option<PathBuf>)>> {
    // 指向 target 自身的不算：第三方 crate 引入的代码会把 OUT_DIR 写进 panic 的位置。
    let inside = [&b"/"[..], cache.rel.as_os_str().as_encoded_bytes(), b"/"].concat();
    let inside = if cfg!(windows) {
        let text = String::from_utf8_lossy(&inside).replace('/', "\\");
        text.into_bytes()
    } else {
        inside
    };
    let found = sched::walk(Channel::Read, outputs, |(at, fingerprint), _| {
        let path = cache.at.join(&at);
        let is_metadata = at.extension() == Some(OsStr::new("rmeta"));
        let has = if is_metadata {
            let data = std::fs::read(&path).unwrap_or_default();
            keeps(&data, cache.mv, &inside, true)
        } else {
            // 已经不在的，或不认识的格式，没有什么可看的。
            let parts = Reader::open(&path).and_then(|mut file| {
                let parts = file.parts()?;
                Ok((file, parts))
            });
            parts.is_ok_and(|(mut file, parts)| {
                let mut has = |ranges: &[Range<u64>], is_metadata| {
                    ranges.iter().any(|range| {
                        let data = file.read(range).unwrap_or_default();
                        keeps(&data, cache.mv, &inside, is_metadata)
                    })
                };
                parts.has_bitcode || has(&parts.data, false) || has(&parts.metadata, true)
            })
        };
        Ok(has.then_some((at, fingerprint)))
    })?;
    Ok(found.into_iter().flatten().collect())
}

/// `data` 里有源工作区的路径。元数据里另外记着源文件的名字，不算在内。
fn keeps(data: &[u8], mv: &Move, inside: &[u8], is_metadata: bool) -> bool {
    mv.pairs.iter().any(|(old, _)| {
        find_all(data, old).any(|at| {
            let rest = &data[at + old.len()..];
            let is_name = is_metadata && {
                let end = rest
                    .iter()
                    .position(|&b| b < b' ' || b == 0xc0 || b == END_OF_NAME);
                end.is_some_and(|end| rest[end] == END_OF_NAME)
            };
            !rest.starts_with(inside) && !is_name
        })
    })
}

/// 运行时会去加载源工作区里的动态库的程序，以及会让别的程序这样做的动态库。
fn linked_to_source<'a>(cache: &Cache, programs: &[&'a Path]) -> Result<Vec<&'a Path>> {
    let found = sched::walk(Channel::Read, programs.to_vec(), |rel, _| {
        let parts = Reader::open(&cache.at.join(rel)).and_then(|mut file| file.parts());
        let parts = parts.unwrap_or_default();
        let own = parts.own_name.iter().filter(|_| !parts.is_macro);
        let mut names = own.chain(&parts.loads);
        Ok(names.any(|name| cache.mv.mentioned_in(name)).then_some(rel))
    })?;
    Ok(found.into_iter().flatten().collect())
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
fn script_runs<'a>(cache: &Cache<'a>) -> Vec<(&'a Path, Vec<&'a Path>)> {
    let mut runs: Vec<(&'a Path, Vec<&'a Path>)> = Vec::new();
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
            cache.write(rel, &new)?;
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
