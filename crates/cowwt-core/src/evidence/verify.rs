//! 四种核对方式：直接计算对象 ID、与 git 的转换结果比较、核对 LFS 指针，以及不核对。

use super::attributes::{hex, Blobs};
use super::rules::Class;
use super::{Rules, Workspace};
use crate::fs::{open_nofollow, FileId, Kind};
use crate::git::cmd::pipe;
use crate::git::index::HashKind;
use crate::git::tracked::local_path;
use crate::sched::{self, Channel};
use anyhow::{Context, Result};
use sha2::Digest;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::Stdio;

const BUFFER: usize = 128 * 1024;
const LFS_HEAD: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
const LFS_MAX_POINTER: u64 = 1024;

/// 待核对的文件：仓库相对路径、应当对应的对象，以及扫描时的身份。
#[derive(Debug, Clone)]
pub struct Item {
    pub path: Vec<u8>,
    pub oid: Vec<u8>,
    pub id: FileId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// 内容等于检出结果。
    Same,
    Differs,
    /// 核对期间文件被改动，没有结论。
    Unstable,
    /// 自定义过滤器，或当前 git 不支持所需的查询。
    Unverifiable,
}

/// 读取 `rel` 的全部内容交给 `f`；身份与 `item` 不符或读取期间变化时返回 `None`。
fn read_stable<T>(
    root: &Path,
    item: &Item,
    f: impl FnOnce(&mut std::fs::File) -> std::io::Result<T>,
) -> Option<T> {
    let mut file = open_nofollow(&root.join(local_path(&item.path))).ok()?;
    if FileId::of(&file).ok()? != item.id {
        return None;
    }
    let out = f(&mut file).ok()?;
    (FileId::of(&file).ok()? == item.id).then_some(out)
}

fn feed<D: Digest>(mut h: D, file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut buf = [0u8; BUFFER];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(h.finalize().to_vec()),
            n => h.update(&buf[..n]),
        }
    }
}

fn object_id(kind: HashKind, size: u64, file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    let head = format!("blob {size}\0");
    match kind {
        HashKind::Sha1 => feed(sha1::Sha1::new_with_prefix(head), file),
        HashKind::Sha256 => feed(sha2::Sha256::new_with_prefix(head), file),
    }
}

fn judge(same: Option<bool>) -> Verdict {
    match same {
        Some(true) => Verdict::Same,
        Some(false) => Verdict::Differs,
        None => Verdict::Unstable,
    }
}

fn check_raw(root: &Path, item: &Item) -> Verdict {
    let kind = if item.oid.len() == 20 {
        HashKind::Sha1
    } else {
        HashKind::Sha256
    };
    if item.id.kind == Kind::Symlink {
        let path = root.join(local_path(&item.path));
        let target = std::fs::read_link(&path).ok().map(|t| {
            let mut bytes = t.into_os_string().into_encoded_bytes();
            if cfg!(windows) {
                bytes
                    .iter_mut()
                    .filter(|b| **b == b'\\')
                    .for_each(|b| *b = b'/');
            }
            kind.object_id("blob", &bytes) == item.oid
        });
        let still = FileId::read(&path).is_ok_and(|id| id == item.id);
        return judge(target.filter(|_| still));
    }
    judge(read_stable(root, item, |f| {
        Ok(object_id(kind, item.id.size, f)? == item.oid)
    }))
}

/// 核对 `root` 下的文件，结果与 `items` 一一对应。
pub fn check(
    root: &Path,
    rules: &Rules,
    workspace: &Workspace,
    items: Vec<Item>,
) -> Result<Vec<Verdict>> {
    let files: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].id.is_file())
        .collect();
    let paths: Vec<&[u8]> = files.iter().map(|&i| items[i].path.as_slice()).collect();
    let mut class = vec![Class::Raw; items.len()];
    for (&i, c) in files.iter().zip(rules.classify(workspace, &paths)?) {
        class[i] = c;
    }
    let mut out = vec![Verdict::Unverifiable; items.len()];
    let of = |c: Class| {
        (0..items.len())
            .filter(|&i| class[i] == c)
            .collect::<Vec<_>>()
    };
    let raw = of(Class::Raw);
    let done = sched::map(Channel::Read, raw.clone(), |i| {
        Ok(check_raw(root, &items[i]))
    })?;
    for (i, verdict) in raw.into_iter().zip(done) {
        out[i] = verdict;
    }
    let converted = of(Class::Converted);
    if !converted.is_empty() {
        // 旧版 git 可能不支持这些选项；没有结论的文件自然交给 git 检出。
        if let Err(e) = check_converted(root, workspace, &items, &converted, &mut out) {
            crate::interrupt::check()?;
            crate::ui::detail(&format!("{e:#}"));
        }
    }
    let lfs = of(Class::Lfs);
    if !lfs.is_empty() {
        for (i, verdict) in check_lfs(root, workspace, &items, lfs)? {
            out[i] = verdict;
        }
    }
    Ok(out)
}

/// 让 git 给出转换后的内容，再与磁盘比较。
///
/// 头部报告的是转换前的长度，不能用来切分输出，因此在每条头部放入随机标记。
fn check_converted(
    root: &Path,
    workspace: &Workspace,
    items: &[Item],
    list: &[usize],
    out: &mut [Verdict],
) -> Result<()> {
    use std::hash::{BuildHasher, Hasher};
    let random = || std::hash::RandomState::new().build_hasher().finish();
    let marker = format!("cowwt-{:016x}{:016x}", random(), random());
    // 查询以换行分隔，带换行的路径无法表达。
    let list: Vec<usize> = list
        .iter()
        .copied()
        .filter(|&i| !items[i].path.contains(&b'\n'))
        .collect();
    let mut input = Vec::new();
    for &i in &list {
        input.extend_from_slice(hex(&items[i].oid).as_bytes());
        input.push(b' ');
        input.extend_from_slice(&items[i].path);
        input.push(b'\n');
    }
    let mut child = workspace
        .git()?
        .args(["cat-file", "--filters"])
        .arg(format!("--batch={marker}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let result = compare_stream(
        BufReader::with_capacity(BUFFER, stdout),
        &marker,
        |n, text| {
            let i = *list.get(n).context("unexpected output from git cat-file")?;
            crate::interrupt::check()?;
            out[i] = judge(read_stable(root, &items[i], |f| {
                let mut mine = Vec::with_capacity(items[i].id.size as usize);
                f.read_to_end(&mut mine)?;
                Ok(mine == text)
            }));
            Ok(())
        },
    );
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let _ = writer.join();
    let seen = result?;
    // 中途失败时，最后一条可能不完整。
    if !status.success() || seen != list.len() {
        for &i in list.iter().skip(seen.saturating_sub(1)) {
            out[i] = Verdict::Unverifiable;
        }
    }
    Ok(())
}

/// 输出形如“标记\n内容\n标记\n内容\n”。逐条交给 `each`，返回条数。
fn compare_stream(
    mut from: impl BufRead,
    marker: &str,
    mut each: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<usize> {
    let head = format!("{marker}\n");
    let mut line = Vec::new();
    let mut content: Vec<u8> = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        let end = from.read_until(b'\n', &mut line)? == 0;
        // 标记总在行首：它前面要么是开头，要么是上一条内容之后的换行。
        if end || line == head.as_bytes() {
            if count > 0 {
                anyhow::ensure!(content.pop() == Some(b'\n'), "truncated output");
                each(count - 1, &content)?;
            }
            if end {
                return Ok(count);
            }
            count += 1;
            content.clear();
        } else {
            anyhow::ensure!(count > 0, "unexpected output from git cat-file");
            content.extend_from_slice(&line);
        }
    }
}

/// 指针里的（SHA-256, 大小）；带扩展的指针还要经过别的程序，不处理。
fn parse_pointer(text: &[u8]) -> Option<(String, u64)> {
    let rest = std::str::from_utf8(text.strip_prefix(LFS_HEAD)?).ok()?;
    let mut lines = rest.lines();
    let oid = lines.next()?.strip_prefix("oid sha256:")?.to_owned();
    let size = lines.next()?.strip_prefix("size ")?.parse().ok()?;
    lines.next().is_none().then_some((oid, size))
}

/// 只用本地已有的内容核对，不会触发下载。磁盘上仍是指针的文件与预期不符，由 git 取回。
fn check_lfs(
    root: &Path,
    workspace: &Workspace,
    items: &[Item],
    list: Vec<usize>,
) -> Result<Vec<(usize, Verdict)>> {
    let input: String = list.iter().map(|&i| hex(&items[i].oid) + "\n").collect();
    let sizes = pipe(
        workspace
            .git()?
            .args(["cat-file", "--batch-check=%(objectsize)"]),
        input.into_bytes(),
        &[0],
    )?;
    // 误加入的大文件不是指针，不必读进内存。
    let small = |line: &str| line.parse::<u64>().is_ok_and(|n| n <= LFS_MAX_POINTER);
    let (pointers, other): (Vec<_>, Vec<_>) = list
        .into_iter()
        .zip(String::from_utf8_lossy(&sizes).lines().map(small))
        .partition(|(_, small)| *small);
    let pointers: Vec<usize> = pointers.into_iter().map(|(i, _)| i).collect();
    let input: String = pointers
        .iter()
        .map(|&i| hex(&items[i].oid) + "\n")
        .collect();
    let blobs = pipe(
        workspace.git()?.args(["cat-file", "--batch"]),
        input.into_bytes(),
        &[0],
    )?;
    let work: Vec<_> = pointers
        .into_iter()
        .zip(Blobs(&blobs).map(parse_pointer))
        .collect();
    let mut out = sched::map(Channel::Read, work, |(i, pointer)| {
        let Some((oid, size)) = pointer else {
            return Ok((i, Verdict::Unverifiable));
        };
        if size != items[i].id.size {
            return Ok((i, Verdict::Differs));
        }
        let same = read_stable(root, &items[i], |f| {
            Ok(hex(&feed(sha2::Sha256::new(), f)?) == oid)
        });
        Ok((i, judge(same)))
    })?;
    out.extend(other.into_iter().map(|(i, _)| (i, Verdict::Unverifiable)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_output_by_marker() {
        let mut got = Vec::new();
        let text = b"M\na\nb\n\nM\n\nM\nno newline\n";
        let n = compare_stream(&text[..], "M", |i, c| {
            got.push((i, c.to_vec()));
            Ok(())
        });
        assert_eq!(n.unwrap(), 3);
        let want: [(usize, Vec<u8>); 3] = [
            (0, b"a\nb\n".to_vec()),
            (1, vec![]),
            (2, b"no newline".to_vec()),
        ];
        assert_eq!(got, want);
        assert!(compare_stream(&b"oops\n"[..], "M", |_, _| Ok(())).is_err());
    }

    #[test]
    fn reads_lfs_pointers() {
        let ok = b"version https://git-lfs.github.com/spec/v1\noid sha256:ab\nsize 12\n";
        assert_eq!(parse_pointer(ok), Some(("ab".into(), 12)));
        let ext = b"version https://git-lfs.github.com/spec/v1\next-0-x sha256:ab\noid sha256:ab\nsize 12\n";
        assert_eq!(parse_pointer(ext), None);
        assert_eq!(parse_pointer(b"plain"), None);
    }
}
