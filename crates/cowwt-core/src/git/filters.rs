//! 用户自定义的检出过滤器。
//!
//! 过滤器可以用任何方式读取它所在的目录：当前路径、已经检出的其他文件、git 目录里的内容。
//! 从命令的文字看不出它依赖什么，因此一律重现原生检出时的情形：在真正的目标目录里执行，
//! 而且索引中排在前面的文件此刻都已就位，后面的都还没有。

use super::cmd::{self, exit_code};
use super::index::Index;
use super::tracked::local_path;
use crate::evidence::{hex, is_attributes_file, is_custom_filter, ATTRIBUTES};
use crate::fs::Anchor;
use crate::txn::discard_staged;
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// 与检出有关、需要在动手之前知道的配置。
#[derive(Debug, Default)]
pub struct Filters {
    /// 驱动名与它在检出时执行的命令（配置项名、取值）。不含标准的 Git LFS，它不关心
    /// 所在的目录。
    drivers: BTreeMap<String, Vec<(String, String)>>,
    /// `core.trustctime` 为假：git 不比较 ctime。
    pub ignores_ctime: bool,
}

impl Filters {
    /// `cmd` 必须处在目标工作区的上下文里。
    pub fn read(mut cmd: Command) -> Result<Self> {
        let keys = r"^(filter\..*\.(smudge|process)|core\.trustctime)$";
        // 没有匹配项时退出码为 1，属于正常情况。
        let out = cmd::pipe(
            cmd.args(["config", "-z", "--get-regexp", keys]),
            Vec::new(),
            &[0, 1],
        )?;
        let mut last = BTreeMap::new();
        for item in String::from_utf8_lossy(&out).split('\0') {
            let (key, value) = item.split_once('\n').unwrap_or((item, ""));
            last.insert(key.to_owned(), value.to_owned());
        }
        let mut out = Self::default();
        for (key, value) in last {
            if key == "core.trustctime" {
                out.ignores_ctime =
                    matches!(&*value.to_ascii_lowercase(), "false" | "no" | "off" | "0");
                continue;
            }
            let Some((name, field)) = key
                .strip_prefix("filter.")
                .and_then(|rest| rest.rsplit_once('.'))
            else {
                continue;
            };
            if is_custom_filter(&key, &value) {
                let commands = out.drivers.entry(name.to_owned()).or_default();
                commands.push((field.to_owned(), value));
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.drivers.is_empty()
    }

    /// 让 `cmd` 写出未经过滤的内容。
    pub fn disable(&self, cmd: &mut Command) -> Result<()> {
        for name in self.drivers.keys() {
            // `-c` 以第一个等号分隔名字与取值。
            ensure!(!name.contains('='), "unsupported filter name {name}");
            for item in ["smudge=", "process=", "required=false"] {
                cmd.arg("-c").arg(format!("filter.{name}.{item}"));
            }
        }
        Ok(())
    }

    /// 让 `cmd` 执行过滤器时去掉临时索引的位置。原生检出时没有这个变量，过滤器里的 git
    /// 命令找到的是工作区自己的索引。
    pub fn conceal_index(&self, cmd: &mut Command) {
        for (name, commands) in &self.drivers {
            // `-c` 无法表达带等号的名字；这样的过滤器照常执行，只是看得到临时索引。
            if name.contains('=') {
                continue;
            }
            for (field, command) in commands {
                cmd.arg("-c").arg(format!(
                    "filter.{name}.{field}=unset GIT_INDEX_FILE; {command}"
                ));
            }
        }
    }

    /// `tree` 中需要过滤的文件在索引里的位置，保持索引的顺序。`git` 处在 `tree` 的上下文里。
    pub fn select(&self, mut git: Command, index: &Index, tree: &Path) -> Result<Vec<usize>> {
        let list: Vec<usize> = (0..index.entries.len())
            .filter(|&i| {
                let entry = &index.entries[i];
                // 稀疏检出时没有写出的文件不必处理。
                entry.is_regular()
                    && tree
                        .join(local_path(&entry.path))
                        .symlink_metadata()
                        .is_ok()
            })
            .collect();
        let names = list
            .iter()
            .flat_map(|&i| [&*index.entries[i].path, b"\0"].concat())
            .collect();
        let out = cmd::pipe(
            git.args(["check-attr", "-z", "--stdin", "filter"]),
            names,
            &[0],
        )?;
        // 每个文件输出“路径、属性名、取值”三段，顺序与输入一致。
        let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
        ensure!(
            fields.as_chunks::<3>().0.len() == list.len(),
            "unexpected output from git check-attr"
        );
        Ok(list
            .into_iter()
            .zip(fields.as_chunks::<3>().0)
            .filter(|(_, group)| {
                std::str::from_utf8(group[2]).is_ok_and(|v| self.drivers.contains_key(v))
            })
            .map(|(i, _)| i)
            .collect())
    }
}

/// 逐个执行过滤器，结果写进私有目录。
///
/// 每处理完一个都要等调用方把它装入目标，下一个才能看到，因此不能一次交给 git 整批检出。
/// 平时只用一个长期运行的 `git cat-file`，省去每个文件一次的启动开销。
pub struct Runner<'a> {
    filters: &'a Filters,
    /// 构造处在目标工作区里、使用临时索引的 git 命令。
    git: &'a dyn Fn() -> Command,
    tree: &'a Path,
    target: &'a Anchor,
    stream: Option<Stream>,
    /// 索引里各级目录的属性文件应有的内容；稀疏检出时没有写出的为 `None`。
    attributes: HashMap<PathBuf, Option<Vec<u8>>>,
}

impl<'a> Runner<'a> {
    /// `tree` 里此刻必须还有 `index` 的全部文件。
    pub fn new(
        filters: &'a Filters,
        git: &'a dyn Fn() -> Command,
        index: &Index,
        tree: &'a Path,
        target: &'a Anchor,
    ) -> Self {
        let attributes = index
            .entries
            .iter()
            .filter(|e| is_attributes_file(&e.path))
            .map(|e| {
                let rel = local_path(&e.path);
                let content = std::fs::read(tree.join(&rel)).ok();
                (rel.parent().unwrap_or(&rel).to_path_buf(), content)
            })
            .collect();
        Self {
            filters,
            git,
            tree,
            target,
            stream: None,
            attributes,
        }
    }

    /// 重新生成 `index` 的第 `i` 个文件，返回退出码。
    pub fn run(&mut self, index: &Index, i: usize) -> Result<i32> {
        let path = &index.entries[i].path;
        let rel = local_path(path);
        // `cat-file` 从目录里读取属性，检出时则以索引为准；两者不同时不能用它。
        if !cmd::fits_batch(path) || !self.sees_attributes(&rel) {
            return self.check_out(path, &rel);
        }
        let stream = match &mut self.stream {
            Some(stream) => stream,
            None => {
                let mut cmd = self.command()?;
                // 它不读索引，过滤器看到的环境因此与原生检出时完全相同。
                cmd.env_remove("GIT_INDEX_FILE");
                self.stream.insert(Stream::start(cmd)?)
            }
        };
        let Some(content) = stream.convert(index.oid(i), path)? else {
            // 必需的过滤器失败时 git 会退出，并且已经说明原因。
            let stream = self.stream.take().context("stream")?;
            return Ok(match stream.finish()? {
                0 => 1,
                code => code,
            });
        };
        if !self.sees_attributes(&rel) {
            return self.check_out(path, &rel);
        }
        std::fs::write(self.tree.join(&rel), content)?;
        Ok(0)
    }

    /// 全部处理完毕。
    pub fn finish(self) -> Result<()> {
        if let Some(stream) = self.stream {
            stream.finish()?;
        }
        Ok(())
    }

    fn command(&self) -> Result<Command> {
        let mut cmd = (self.git)();
        // 相对当前目录，而当前目录就是最初打开的那个；原生检出时也是这个值。
        cmd.env("GIT_WORK_TREE", ".");
        #[cfg(unix)]
        self.target.enter(&mut cmd)?;
        Ok(cmd)
    }

    /// 目标里对 `rel` 起作用的属性文件，此刻是否都与索引一致。它们可能排在 `rel` 后面而
    /// 还没有装入，也可能刚被用户改动。
    fn sees_attributes(&self, rel: &Path) -> bool {
        rel.ancestors().skip(1).all(|dir| {
            let now = std::fs::read(self.target.path().join(dir).join(ATTRIBUTES));
            match (now, self.attributes.get(dir)) {
                (Ok(now), Some(Some(want))) => now == *want,
                (Err(e), None) => e.kind() == ErrorKind::NotFound,
                _ => false,
            }
        })
    }

    /// 由 git 单独检出这一个文件。
    fn check_out(&self, path: &[u8], rel: &Path) -> Result<i32> {
        discard_staged(self.tree, rel)?;
        let mut prefix = OsString::from("--prefix=");
        prefix.push(self.tree);
        prefix.push("/");
        let mut cmd = self.command()?;
        self.filters.conceal_index(&mut cmd);
        let mut child = cmd
            .arg("checkout-index")
            .arg(prefix)
            .args(["-z", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // git 提前退出时写入会失败，以它的退出码为准。
            let _ = stdin.write_all(&[path, b"\0"].concat());
        }
        Ok(exit_code(child.wait()?))
    }
}

/// 一问一答的 `git cat-file --filters`。
struct Stream {
    child: Child,
    ask: ChildStdin,
    answer: BufReader<ChildStdout>,
    /// 每条内容之前的标记。
    head: String,
    /// 一个不存在的对象名。紧接着询问它，回答就标出了上一条内容的结尾：git 报告的长度是
    /// 转换之前的，不能用来切分。
    end: String,
}

impl Stream {
    fn start(mut cmd: Command) -> Result<Self> {
        let marker = cmd::random_marker();
        let mut child = cmd
            .args(["cat-file", "--filters"])
            .arg(format!("--batch={marker}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let ask = child.stdin.take().context("stdin")?;
        let answer = BufReader::new(child.stdout.take().context("stdout")?);
        Ok(Self {
            child,
            ask,
            answer,
            head: format!("{marker}\n"),
            end: format!("{marker}-end"),
        })
    }

    /// git 没有给出完整内容就退出时返回 `None`。
    fn convert(&mut self, oid: &[u8], path: &[u8]) -> Result<Option<Vec<u8>>> {
        let end = &self.end;
        let input = [
            hex(oid).as_bytes(),
            b" ",
            path,
            format!("\n{end} end\n").as_bytes(),
        ]
        .concat();
        match self.ask.write_all(&input).and_then(|()| self.ask.flush()) {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(None),
            other => other?,
        }
        let mut line = Vec::new();
        if self.answer.read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        ensure!(
            line == self.head.as_bytes(),
            "unexpected output from git cat-file"
        );
        let last = format!("{end} missing\n");
        let mut content = Vec::new();
        loop {
            line.clear();
            if self.answer.read_until(b'\n', &mut line)? == 0 {
                return Ok(None);
            }
            if line == last.as_bytes() {
                // 内容之后总有一个换行，不属于内容。
                ensure!(content.pop() == Some(b'\n'), "truncated output");
                return Ok(Some(content));
            }
            content.extend_from_slice(&line);
        }
    }

    fn finish(self) -> Result<i32> {
        let Self {
            mut child,
            ask,
            answer,
            ..
        } = self;
        // 关闭两端之后 git 才会退出。
        drop((ask, answer));
        Ok(exit_code(child.wait()?))
    }
}
