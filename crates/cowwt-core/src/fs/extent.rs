//! 查询文件数据块的物理位置，用来证明两个文件确实共享存储。

use std::io;
use std::path::Path;

/// 返回首个数据块的物理偏移；空文件、内联数据或平台不支持时为 `None`。
#[cfg(target_os = "macos")]
pub fn first_extent(path: &Path) -> io::Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    // SAFETY: F_LOG2PHYS 只写入传入的结构体；描述符在调用期间有效。
    unsafe {
        let mut info: libc::log2phys = std::mem::zeroed();
        if libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS, &mut info) == -1 {
            return Ok(None);
        }
        let offset = info.l2p_devoffset;
        Ok((offset > 0).then_some(offset as u64))
    }
}

#[cfg(target_os = "linux")]
pub fn first_extent(path: &Path) -> io::Result<Option<u64>> {
    let file = std::fs::File::open(path)?;
    Ok(fiemap::read(&file, 0, 1)?
        .and_then(|list| list.first().map(|e| e.physical))
        .filter(|&at| at > 0))
}

/// 一段连续数据：（文件内偏移, 物理偏移, 长度）。
pub type Extent = (u64, u64, u64);

/// 文件的全部数据块；内联、延迟分配等没有确定位置的数据，以及不支持查询的平台返回 `None`。
#[cfg(target_os = "linux")]
pub fn extents(file: &std::fs::File) -> io::Result<Option<Vec<Extent>>> {
    let mut out = Vec::new();
    let mut from = 0;
    loop {
        let Some(list) = fiemap::read(file, from, fiemap::BATCH)? else {
            return Ok(None);
        };
        let Some(last) = list.last() else {
            return Ok(Some(out));
        };
        let done = last.flags & fiemap::LAST != 0;
        from = last.logical + last.length;
        out.extend(list.iter().map(|e| (e.logical, e.physical, e.length)));
        if done {
            return Ok(Some(out));
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn extents(_file: &std::fs::File) -> io::Result<Option<Vec<Extent>>> {
    Ok(None)
}

#[cfg(target_os = "linux")]
mod fiemap {
    use std::io;
    use std::os::fd::AsRawFd;

    /// `_IOWR('f', 11, struct fiemap)`
    const FS_IOC_FIEMAP: u64 = 0xC020_660B;
    const FLAG_SYNC: u32 = 1;
    /// 位置未知、延迟分配或内联的数据没有可比较的物理地址。
    const UNUSABLE: u32 = 0x2 | 0x4 | 0x200;
    pub const LAST: u32 = 1;
    pub const BATCH: usize = 64;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct Entry {
        pub logical: u64,
        pub physical: u64,
        pub length: u64,
        reserved64: [u64; 2],
        pub flags: u32,
        reserved32: [u32; 3],
    }

    #[repr(C)]
    struct Request {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        entries: [Entry; BATCH],
    }

    /// 从 `start` 起最多读取 `count` 段；文件系统不支持或位置不确定时返回 `None`。
    pub fn read(file: &std::fs::File, start: u64, count: usize) -> io::Result<Option<Vec<Entry>>> {
        let mut map = Request {
            start,
            length: u64::MAX - start,
            flags: FLAG_SYNC,
            mapped: 0,
            count: count.min(BATCH) as u32,
            reserved: 0,
            entries: [Entry::default(); BATCH],
        };
        // SAFETY: 布局与内核 fiemap 加 fiemap_extent 数组一致，count 不超过数组长度。
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) };
        if rc != 0 {
            return Ok(None);
        }
        let list = map.entries[..(map.mapped as usize).min(BATCH)].to_vec();
        Ok((!list.iter().any(|e| e.flags & UNUSABLE != 0)).then_some(list))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn first_extent(_path: &Path) -> io::Result<Option<u64>> {
    Ok(None)
}
