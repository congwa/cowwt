//! 编译产物里哪些内容会在运行时用到。
//!
//! 调试信息里到处是源码的绝对路径，它们不影响运行；写进常量的路径、要加载的动态库却会让程序
//! 去用源工作区的文件。两者在文件里分开存放，这里只取后者。只读需要的几段，不读整个文件。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

/// 一个程序、目标文件或静态库里会用到的内容。
#[derive(Debug, Default)]
pub(super) struct Parts {
    /// 常量与数据所在的位置，不含指令与调试信息。
    pub data: Vec<Range<u64>>,
    /// 动态库与过程宏里供编译器读取的元数据，源文件的名字也在里面。
    pub metadata: Vec<Range<u64>>,
    /// 有 LLVM 位码：开启链接时优化后没有机器码，字符串不按字节存放，看不出用到了什么。
    pub has_bitcode: bool,
    /// 运行时要加载的动态库与查找它们的目录。只在 macOS 的格式里收集。
    pub loads: Vec<Vec<u8>>,
    /// 动态库登记的自己的位置：链接它的程序会照着去加载。
    pub own_name: Option<Vec<u8>>,
    /// 供编译器加载的过程宏。没有程序会链接它，登记的位置不起作用。
    pub is_macro: bool,
}

impl Parts {
    /// `name` 以这一段的名字开头。
    fn section(&mut self, name: &[u8], at: Range<u64>) {
        if name.starts_with(b".rustc\0") {
            self.metadata.push(at);
        } else {
            self.data.push(at);
        }
    }
}

pub(super) struct Reader {
    file: File,
    len: u64,
}

/// 表格都很小；声称更大的不是这几种格式。
const MAX_TABLE: u64 = 16 << 20;

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    pub fn read(&mut self, range: &Range<u64>) -> io::Result<Vec<u8>> {
        if range.start > range.end || range.end > self.len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.file.seek(SeekFrom::Start(range.start))?;
        let mut out = Vec::new();
        (&mut self.file)
            .take(range.end - range.start)
            .read_to_end(&mut out)?;
        if out.len() as u64 != range.end - range.start {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(out)
    }

    fn table(&mut self, start: u64, len: u64) -> io::Result<Vec<u8>> {
        if len > MAX_TABLE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.read(&(start..start.saturating_add(len)))
    }

    /// 不是认识的格式时为空。
    pub fn parts(&mut self) -> io::Result<Parts> {
        let mut out = Parts::default();
        let all = 0..self.len;
        if self.len >= 8 && self.table(0, 8)? == b"!<arch>\n" {
            self.archive(&mut out)?;
        } else {
            self.object(all, &mut out)?;
        }
        Ok(out)
    }

    /// 静态库：逐个成员读取。
    fn archive(&mut self, out: &mut Parts) -> io::Result<()> {
        const HEADER: u64 = 60;
        let mut at = 8;
        while at + HEADER <= self.len {
            let header = self.table(at, HEADER)?;
            let size = std::str::from_utf8(&header[48..58]).ok();
            let size: Option<u64> = size.and_then(|size| size.trim().parse().ok());
            let Some(size) = size.filter(|_| header.ends_with(b"`\n")) else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            let end = (at + HEADER).saturating_add(size);
            // 较长的名字放在内容的开头。
            let name = std::str::from_utf8(&header[..16]).unwrap_or_default();
            let name = name.trim().strip_prefix("#1/");
            let skip: u64 = name.and_then(|len| len.parse().ok()).unwrap_or(0);
            self.object((at + HEADER).saturating_add(skip)..end, out)?;
            at = end + end % 2;
        }
        Ok(())
    }

    fn object(&mut self, at: Range<u64>, out: &mut Parts) -> io::Result<()> {
        if at.end < at.start.saturating_add(64) || at.end > self.len {
            return Ok(());
        }
        let head = self.table(at.start, 64)?;
        match &head[..4] {
            [0xcf, 0xfa, 0xed, 0xfe] => self.mach(at.start, &head, out),
            [0xca, 0xfe, 0xba, 0xbe] => self.universal(at.start, &head, out),
            [0x7f, b'E', b'L', b'F'] if head[4..6] == [2, 1] => self.elf(at.start, &head, out),
            [b'M', b'Z', ..] => {
                let start = u64::from(u32_at(&head, 0x3c));
                let head = self.table(at.start + start, 24)?;
                match head.strip_prefix(b"PE\0\0") {
                    Some(head) => self.coff(at.start, at.start + start + 4, head, out),
                    None => Ok(()),
                }
            }
            [b'B', b'C', 0xc0, 0xde] | [0xde, 0xc0, 0x17, 0x0b] => {
                out.has_bitcode = true;
                Ok(())
            }
            [0x64, 0x86, ..] | [0x64, 0xaa, ..] => self.coff(at.start, at.start, &head, out),
            _ => Ok(()),
        }
    }

    /// 一个文件里放着几种处理器的版本。
    fn universal(&mut self, start: u64, head: &[u8], out: &mut Parts) -> io::Result<()> {
        // Java 的 class 文件开头相同，那里的数字大得多。
        let count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        if count > 16 {
            return Ok(());
        }
        let table = self.table(start + 8, u64::from(count) * 20)?;
        for one in table.as_chunks::<20>().0 {
            let at = start + u64::from(u32::from_be_bytes([one[8], one[9], one[10], one[11]]));
            if self.len >= at + 64 {
                let head = self.table(at, 64)?;
                if head[..4] == [0xcf, 0xfa, 0xed, 0xfe] {
                    self.mach(at, &head, out)?;
                }
            }
        }
        Ok(())
    }

    fn mach(&mut self, start: u64, head: &[u8], out: &mut Parts) -> io::Result<()> {
        const SEGMENT: u32 = 0x19;
        const OWN_NAME: u32 = 0x0d;
        const RPATH: u32 = 0x1c;
        /// 几种加载动态库的命令，去掉表示“必须认识”的最高位。
        const LOADS: [u32; 5] = [0x0c, 0x18, 0x1f, 0x20, 0x23];
        const EXPORTS: u32 = 0x33;
        const DYLD_INFO: u32 = 0x22;
        const INSTRUCTIONS: u32 = 0x8000_0000;
        /// 不占文件空间的几类。
        const ZERO_FILLED: [u32; 3] = [0x01, 0x0c, 0x12];

        let commands = self.table(start + 32, u64::from(u32_at(head, 20)))?;
        let mut rest = commands.as_slice();
        while rest.len() >= 8 {
            let size = u32_at(rest, 4) as usize;
            if size < 8 || size > rest.len() {
                break;
            }
            let (command, after) = rest.split_at(size);
            rest = after;
            let kind = u32_at(command, 0) & 0x7fff_ffff;
            let text = || {
                let text = command.get(u32_at(command, 8) as usize..)?;
                Some(text.split(|&b| b == 0).next()?.to_vec())
            };
            if kind == SEGMENT && size >= 72 {
                for one in command[72..].as_chunks::<80>().0 {
                    let flags = u32_at(one, 64);
                    let is_debug = one[16..32].starts_with(b"__DWARF");
                    if is_debug
                        || flags & INSTRUCTIONS != 0
                        || ZERO_FILLED.contains(&(flags & 0xff))
                    {
                        continue;
                    }
                    let at = start + u64::from(u32_at(one, 48));
                    let at = at..at.saturating_add(u64_at(one, 40));
                    out.section(one, at);
                }
            } else if kind == OWN_NAME && size >= 12 {
                out.own_name = text();
            } else if (kind == RPATH || LOADS.contains(&kind)) && size >= 12 {
                out.loads.extend(text());
            } else if (kind == EXPORTS && size >= 16) || (kind == DYLD_INFO && size >= 48) {
                let place = if kind == EXPORTS { 8 } else { 40 };
                let (at, len) = (u32_at(command, place), u32_at(command, place + 4));
                let names = self.table(start + u64::from(at), u64::from(len));
                out.is_macro |= names.is_ok_and(|n| contains(&n, b"rustc_proc_macro_decls"));
            }
        }
        Ok(())
    }

    fn elf(&mut self, start: u64, head: &[u8], out: &mut Parts) -> io::Result<()> {
        const IN_MEMORY: u64 = 2;
        const INSTRUCTIONS: u64 = 4;
        const NO_CONTENT: u32 = 8;
        let size = u64::from(u16_at(head, 0x3a));
        if size < 64 {
            return Ok(());
        }
        let count = u64::from(u16_at(head, 0x3c));
        let table = self.table(start.saturating_add(u64_at(head, 0x28)), size * count)?;
        for one in table.chunks_exact(size as usize) {
            let flags = u64_at(one, 8);
            if flags & IN_MEMORY == 0 || flags & INSTRUCTIONS != 0 || u32_at(one, 4) == NO_CONTENT {
                continue;
            }
            let at = start.saturating_add(u64_at(one, 24));
            out.data.push(at..at.saturating_add(u64_at(one, 32)));
        }
        Ok(())
    }

    /// `header` 是文件头的位置，`head` 是它的内容；各段的位置从 `start` 算起。
    fn coff(&mut self, start: u64, header: u64, head: &[u8], out: &mut Parts) -> io::Result<()> {
        const INSTRUCTIONS: u32 = 0x20;
        const NO_CONTENT: u32 = 0x80;
        /// 只给链接器看，不进入程序：静态库里的元数据与位码。
        const NOT_LINKED: u32 = 0x200 | 0x800;
        let count = u64::from(u16_at(head, 2));
        let table = header + 20 + u64::from(u16_at(head, 16));
        for one in self.table(table, count * 40)?.as_chunks::<40>().0 {
            let flags = u32_at(one, 36);
            // 名字超过八个字符的只有调试信息。
            let is_debug = one.starts_with(b".debug") || one[0] == b'/';
            if is_debug || flags & (INSTRUCTIONS | NO_CONTENT | NOT_LINKED) != 0 {
                continue;
            }
            let at = start + u64::from(u32_at(one, 20));
            out.section(one, at..at + u64::from(u32_at(one, 16)));
        }
        Ok(())
    }
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from(u32_at(data, at)) | u64::from(u32_at(data, at + 4)) << 32
}

/// `needle` 每次出现的位置。常量在文件里首尾相接，两侧是什么字符说明不了什么。
pub(super) fn find_all<'a>(data: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let mut at = 0;
    std::iter::from_fn(move || {
        let first = *needle.first()?;
        loop {
            at += data.get(at..)?.iter().position(|&b| b == first)?;
            let here = at;
            at += 1;
            if data[here..].starts_with(needle) {
                return Some(here);
            }
        }
    })
}

fn contains(data: &[u8], needle: &[u8]) -> bool {
    find_all(data, needle).next().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本测试程序自己：常量里有这个字符串，解析出来的内容里就应当找得到。
    #[test]
    fn finds_the_constants_of_this_program() {
        const MARK: &str = "a constant of the binary parser test";
        let mut file = Reader::open(&std::env::current_exe().unwrap()).unwrap();
        let parts = file.parts().unwrap();
        assert!(!parts.data.is_empty() && !parts.is_macro);
        let mut found = parts.data.iter().map(|at| file.read(at).unwrap());
        assert!(found.any(|data| contains(&data, std::hint::black_box(MARK).as_bytes())));
    }

    /// Windows 的目标文件：元数据与位码各在一段里，链接时去掉。
    #[test]
    fn sections_that_are_not_linked_do_not_count() {
        let sections: [(&[u8; 8], u32); 6] = [
            (b".rdata\0\0", 0x4000_0040),
            (b".rmeta\0\0", 0x0010_0800),
            (b"/0\0\0\0\0\0\0", 0xc010_0800),
            (b".debug$S", 0x4200_0040),
            (b".text\0\0\0", 0x6000_0020),
            (b".rustc\0\0", 0x4000_0040),
        ];
        let mut object = vec![0; 20];
        object[..4].copy_from_slice(&[0x64, 0x86, sections.len() as u8, 0]);
        for (i, (name, flags)) in sections.iter().enumerate() {
            let mut head = [0; 40];
            head[..8].copy_from_slice(*name);
            head[16..20].copy_from_slice(&4_u32.to_le_bytes());
            head[20..24].copy_from_slice(&(i as u32 * 4).to_le_bytes());
            head[36..].copy_from_slice(&flags.to_le_bytes());
            object.extend(head);
        }
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("x.o");
        std::fs::write(&at, object).unwrap();
        let parts = Reader::open(&at).unwrap().parts().unwrap();
        let starts = |at: &[Range<u64>]| at.iter().map(|at| at.start).collect::<Vec<_>>();
        assert_eq!(
            (starts(&parts.data), starts(&parts.metadata)),
            (vec![0], vec![20])
        );
        assert!(!parts.has_bitcode);
        for magic in [*b"BC\xc0\xde", [0xde, 0xc0, 0x17, 0x0b]] {
            std::fs::write(&at, [&magic[..], &[0; 80]].concat()).unwrap();
            let parts = Reader::open(&at).unwrap().parts().unwrap();
            assert!(parts.has_bitcode && parts.data.is_empty());
        }
    }

    #[test]
    fn damaged_files_are_errors_or_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("x");
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let read = |data: &[u8]| {
            std::fs::write(&at, data).unwrap();
            let mut file = Reader::open(&at).unwrap();
            let parts = file.parts().unwrap_or_default();
            parts.data.iter().filter(|r| file.read(r).is_ok()).count()
        };
        assert_eq!(read(b""), 0);
        assert_eq!(read(b"#!/bin/sh\necho 1\n"), 0);
        assert_eq!(read(&[&b"!<arch>\n"[..], &[b'9'; 70]].concat()), 0);
        for len in [4, 63, 64, 100, 700, 4096] {
            read(&own[..len]);
            let mut broken = own[..4096].to_vec();
            broken[len.min(4000)..].fill(0xff);
            read(&broken);
        }
    }
}
