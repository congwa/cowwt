//! 只含属性文件的私有目录，作为向 git 询问转换规则时的“工作区”。
//!
//! 属性取自索引而不是磁盘：磁盘上的可能被改过，而新工作区检出时依据的是提交里的内容。
#![allow(clippy::disallowed_methods)]

use super::rules::{Rules, ATTRIBUTES};
use crate::fs::Kind;
use crate::git::cmd::{offline, pipe};
use crate::git::index::Index;
use crate::git::tracked::local_path;
use crate::git::Git;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

pub fn is_attributes_file(path: &[u8]) -> bool {
    path.rsplit(|&b| b == b'/').next() == Some(ATTRIBUTES.as_bytes())
}

/// 首次用到时才建立：全部文件都已有记录时完全不需要。
pub struct Workspace<'a> {
    git: &'a Git,
    git_dir: PathBuf,
    dir: PathBuf,
    index: &'a Index,
    /// 该目录不是真正的工作区，用户级属性文件的相对路径要另外指明。
    option: OsString,
    ready: Mutex<bool>,
}

impl<'a> Workspace<'a> {
    /// `git_dir` 是目标工作区的 git 目录，`dir` 是尚不存在的私有目录，属性取自 `index`。
    pub fn new(
        git: &'a Git,
        git_dir: &Path,
        dir: PathBuf,
        index: &'a Index,
        rules: &Rules,
    ) -> Self {
        Self {
            git,
            git_dir: git_dir.to_path_buf(),
            dir,
            index,
            option: rules.attributes_option(),
            ready: Mutex::new(false),
        }
    }

    /// 在该目录的上下文里执行 git。
    pub fn git(&self) -> Result<Command> {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        if !*ready {
            self.prepare()?;
            *ready = true;
        }
        Ok(self.command())
    }

    fn command(&self) -> Command {
        // 指向不存在的索引：属性已经写成文件，不需要再读别处。
        let index = self.dir.with_extension("no-index");
        let mut cmd = self.git.detached(&self.git_dir, &self.dir, &index);
        offline(&mut cmd);
        cmd.arg("-c").arg(&self.option);
        cmd
    }

    /// 写出索引中的全部属性文件。
    fn prepare(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let entries = &self.index.entries;
        let wanted: Vec<usize> = (0..entries.len())
            .filter(|&i| entries[i].is_regular() && is_attributes_file(&entries[i].path))
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let input: String = wanted
            .iter()
            .map(|&i| hex(self.index.oid(i)) + "\n")
            .collect();
        let out = pipe(
            self.command().args(["cat-file", "--batch"]),
            input.into_bytes(),
            &[0],
        )?;
        let mut blobs = Blobs(&out);
        for i in wanted {
            // 部分克隆里，稀疏检出范围之外的可能没有下载；它们只管同样没有检出的文件。
            let missing = format!("{} missing\n", hex(self.index.oid(i)));
            if !entries[i].is_plain(Kind::File { executable: false })
                && !entries[i].is_plain(Kind::File { executable: true })
            {
                if let Some(rest) = blobs.0.strip_prefix(missing.as_bytes()) {
                    blobs.0 = rest;
                    continue;
                }
            }
            let content = blobs
                .next()
                .context("unexpected output from git cat-file")?;
            let path = self.dir.join(local_path(&entries[i].path));
            std::fs::create_dir_all(path.parent().unwrap_or(&self.dir))?;
            std::fs::write(path, content)?;
        }
        Ok(())
    }
}

/// 依次取出 `git cat-file --batch` 输出中的对象内容；缺失的对象会使迭代结束。
pub struct Blobs<'a>(pub &'a [u8]);

impl<'a> Iterator for Blobs<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let end = self.0.iter().position(|&b| b == b'\n')?;
        let size: usize = std::str::from_utf8(&self.0[..end])
            .ok()?
            .rsplit(' ')
            .next()?
            .parse()
            .ok()?;
        let content = self.0.get(end + 1..end + 1 + size)?;
        self.0 = self.0.get(end + 2 + size..)?;
        Some(content)
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
