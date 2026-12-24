//! 查询文件首个数据块的物理位置，用来证明两个文件确实共享存储。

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
    use std::os::fd::AsRawFd;

    /// `_IOWR('f', 11, struct fiemap)`
    const FS_IOC_FIEMAP: u64 = 0xC020_660B;
    const FIEMAP_FLAG_SYNC: u32 = 1;
    /// 位置未知、延迟分配或内联的数据没有可比较的物理地址。
    const UNUSABLE: u32 = 0x2 | 0x4 | 0x200;

    #[repr(C)]
    #[derive(Default)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        logical: u64,
        physical: u64,
        extent_length: u64,
        reserved64: [u64; 2],
        extent_flags: u32,
        reserved32: [u32; 3],
    }

    let file = std::fs::File::open(path)?;
    let mut map = Fiemap {
        length: u64::MAX,
        flags: FIEMAP_FLAG_SYNC,
        count: 1,
        ..Default::default()
    };
    // SAFETY: 结构体布局与内核 fiemap 加一个 fiemap_extent 一致，count 限定只写一项。
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) };
    if rc != 0 || map.mapped == 0 || map.extent_flags & UNUSABLE != 0 {
        return Ok(None);
    }
    Ok(Some(map.physical))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn first_extent(_path: &Path) -> io::Result<Option<u64>> {
    Ok(None)
}
