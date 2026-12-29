//! Python 虚拟环境：启动脚本、激活脚本和可编辑安装都记录了绝对路径。

use super::{Cache, Move, Relocator};
use crate::config::Relocate;
use crate::fs::TreeScan;
use anyhow::Result;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub struct PythonVenv;

const MARKER: &str = "pyvenv.cfg";
const SCRIPT_DIRS: [&str; 2] = ["bin", "Scripts"];
/// Linux 旧内核对 shebang 行的长度上限；超出时改用 sh 转发。
const MAX_SHEBANG: usize = 127;
const ZIP_MAGIC: &[u8] = b"PK\x03\x04";

impl Relocator for PythonVenv {
    fn enabled(&self, cfg: &Relocate) -> bool {
        cfg.python_venv
    }

    fn tells<'a>(&self, cache: &Cache<'a>) -> Vec<&'a PathBuf> {
        let mut out = Vec::new();
        for root in roots(cache.scan) {
            for rel in &cache.scan.files {
                let inner = rel.strip_prefix(root);
                if inner.is_ok_and(|inner| in_scripts(inner) || records_paths(inner)) {
                    out.push(rel);
                }
            }
        }
        out
    }

    fn run(&self, cache: &Cache) -> Result<usize> {
        let mut changed = 0;
        for root in roots(cache.scan) {
            for rel in &cache.scan.files {
                let Ok(inner) = rel.strip_prefix(root) else {
                    continue;
                };
                let in_scripts = in_scripts(inner);
                let done = if in_scripts && inner.extension() == Some(OsStr::new("exe")) {
                    relocate_launcher(cache, rel)?
                } else if in_scripts {
                    relocate_script(cache, rel)?
                } else if records_paths(inner) {
                    cache.rewrite_text(rel)?
                } else {
                    false
                };
                changed += usize::from(done);
            }
        }
        Ok(changed)
    }
}

/// 各个虚拟环境所在的目录。
fn roots(scan: &TreeScan) -> impl Iterator<Item = &Path> {
    let marks = scan.files.iter();
    marks
        .filter(|p| p.file_name() == Some(OsStr::new(MARKER)))
        .map(|p| p.parent().unwrap_or(Path::new("")))
}

fn in_scripts(inner: &Path) -> bool {
    inner
        .parent()
        .is_some_and(|p| SCRIPT_DIRS.iter().any(|d| p == Path::new(d)))
}

/// 虚拟环境里除脚本以外会保存绝对路径的文件。
fn records_paths(rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    name == MARKER
        || name == "direct_url.json"
        // 卸载时按 RECORD 删除文件，留着旧路径会删到源目录。
        || name == "RECORD"
        || name.ends_with(".pth")
        || name.ends_with(".egg-link")
        // 可编辑安装的加载代码，各个构建工具起的名字不同，例如 `__editable___x_finder.py`、
        // `_editable_impl_x.py`、`_editable_skbc_x.py`。
        || (name.contains("editable") && name.ends_with(".py"))
}

fn relocate_script(cache: &Cache, rel: &Path) -> Result<bool> {
    let Some(new) = cache.text(rel).and_then(|t| cache.mv.rewrite(&t)) else {
        return Ok(false);
    };
    cache.write(rel, &shorten_shebang(new))?;
    Ok(true)
}

/// shebang 过长时换成 sh / python 双语法写法，由 sh 去启动解释器。
fn shorten_shebang(script: Vec<u8>) -> Vec<u8> {
    let end = script
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(script.len());
    let line = &script[..end];
    let is_python = line.starts_with(b"#!/") && line.windows(6).any(|w| w == b"python");
    if !is_python || line.len() <= MAX_SHEBANG || cfg!(windows) {
        return script;
    }
    let mut out = b"#!/bin/sh\n'''exec' \"".to_vec();
    out.extend_from_slice(&line[2..]);
    out.extend_from_slice(b"\" \"$0\" \"$@\"\n' '''");
    out.extend_from_slice(&script[end..]);
    out
}

/// Windows 启动器结构为“可执行文件 + shebang 行 + zip”，只替换中间的 shebang。
fn relocate_launcher(cache: &Cache, rel: &Path) -> Result<bool> {
    let Ok(data) = std::fs::read(cache.at.join(rel)) else {
        return Ok(false);
    };
    let Some(new) = rewrite_launcher(&data, cache.mv) else {
        return Ok(false);
    };
    cache.write(rel, &new)?;
    Ok(true)
}

fn rewrite_launcher(data: &[u8], mv: &Move) -> Option<Vec<u8>> {
    let zip = rfind(data, ZIP_MAGIC, |rest| {
        // 只有紧跟在换行之后的本地文件头才是附加的 zip 开头。
        rest.last() == Some(&b'\n')
    })?;
    let shebang = rfind(&data[..zip], b"#!", |_| true)?;
    let line = mv.rewrite(&data[shebang..zip])?;
    let mut out = data[..shebang].to_vec();
    out.extend_from_slice(&line);
    out.extend_from_slice(&data[zip..]);
    Some(out)
}

fn rfind(data: &[u8], needle: &[u8], accept: impl Fn(&[u8]) -> bool) -> Option<usize> {
    (0..=data.len().checked_sub(needle.len())?)
        .rev()
        .find(|&i| data[i..].starts_with(needle) && accept(&data[..i]))
}

#[cfg(test)]
mod tests {
    use super::super::native;
    use super::*;

    #[test]
    fn launcher_shebang_is_replaced_in_place() {
        let mv = Move::new(
            Path::new(&native("/old/wt")),
            Path::new(&native("/new/place")),
        );
        let mut exe = b"MZ\0\0#!noise".to_vec();
        let python = |root| native(&format!("{root}/.venv/Scripts/python.exe"));
        exe.extend_from_slice(format!("#!{}\r\nPK\x03\x04zipdata", python("/old/wt")).as_bytes());
        let out = rewrite_launcher(&exe, &mv).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains(&format!("#!{}\r\nPK", python("/new/place"))));
        assert!(text.starts_with("MZ\0\0#!noise") && text.ends_with("zipdata"));
        assert!(rewrite_launcher(b"MZ plain", &mv).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn long_shebang_uses_sh_trampoline() {
        let long = format!("#!/{}/bin/python3\nprint(1)\n", "d".repeat(200));
        let out = String::from_utf8(shorten_shebang(long.into_bytes())).unwrap();
        assert!(out.starts_with("#!/bin/sh\n'''exec' \"/ddd"));
        assert!(out.ends_with("' '''\nprint(1)\n"));
        let short = b"#!/a/python\n".to_vec();
        assert_eq!(shorten_shebang(short.clone()), short);
    }
}
