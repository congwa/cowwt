//! Windows：ReFS / Dev Drive 的 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 块克隆。
//!
//! NTFS 没有块克隆能力，调用会直接失败并由上层走安全降级。

use cowwt_git_shim::lang::pick;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceW, GetVolumeInformationW, GetVolumePathNameW, FILE_ATTRIBUTE_SPARSE_FILE,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_GET_INTEGRITY_INFORMATION,
    FSCTL_GET_INTEGRITY_INFORMATION_BUFFER, FSCTL_SET_INTEGRITY_INFORMATION,
    FSCTL_SET_INTEGRITY_INFORMATION_BUFFER, FSCTL_SET_REPARSE_POINT, FSCTL_SET_SPARSE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

pub const MECHANISM: &str = "FSCTL_DUPLICATE_EXTENTS_TO_FILE";

/// 单次克隆的长度上限是 4 GiB，取 1 GiB 保证与任何簇大小对齐。
const CHUNK: u64 = 1 << 30;
const MAX_PATH_BUF: usize = 1024;
const GENERIC_WRITE: u32 = 0x4000_0000;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn ioctl(file: &File, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<()> {
    let mut returned = 0u32;
    // SAFETY: 句柄在调用期间有效，缓冲区指针与长度来自同一切片。
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            code,
            if input.is_empty() {
                std::ptr::null()
            } else {
                input.as_ptr().cast()
            },
            input.len() as u32,
            if output.is_empty() {
                std::ptr::null_mut()
            } else {
                output.as_mut_ptr().cast()
            },
            output.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 把纯数据结构体视为字节。
fn bytes_of<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: T 是 windows-sys 的 repr(C) 数据结构，只读访问其内存。
    unsafe { std::slice::from_raw_parts((value as *const T).cast(), std::mem::size_of::<T>()) }
}

fn volume_root(path: &Path) -> io::Result<Vec<u16>> {
    let input = wide(path);
    let mut buf = vec![0u16; MAX_PATH_BUF];
    // SAFETY: 输入以 NUL 结尾，输出缓冲区长度如实传入。
    let ok = unsafe { GetVolumePathNameW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn cluster_size(path: &Path) -> io::Result<u64> {
    let root = volume_root(path)?;
    let (mut sectors, mut bytes, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: root 以 NUL 结尾，其余为有效的输出指针。
    let ok = unsafe {
        GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors,
            &mut bytes,
            &mut free,
            &mut total,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(sectors) * u64::from(bytes))
}

pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        return super::replica::copy_link(src, dst);
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            pick(
                "只能克隆普通文件和链接",
                "only regular files and links can be cloned",
            ),
        ));
    }
    clone_handle(&File::open(src)?, dst)
}

pub fn clone_handle(from: &File, dst: &Path) -> io::Result<()> {
    let meta = from.metadata()?;
    let to = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dst)?;
    let result = clone_extents(from, &to, &meta, dst);
    drop(to);
    let result = result.and_then(|()| std::fs::set_permissions(dst, meta.permissions()));
    if result.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    result
}

fn clone_extents(from: &File, to: &File, meta: &std::fs::Metadata, dst: &Path) -> io::Result<()> {
    // 稀疏属性与完整性流设置必须与源一致，否则内核拒绝共享数据块。
    if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
        ioctl(to, FSCTL_SET_SPARSE, &[], &mut [])?;
    }
    copy_integrity(from, to)?;

    let len = meta.len();
    to.set_len(len)?;
    let mut offset = 0;
    while offset < len {
        let count = (len - offset).min(CHUNK);
        share_range(from, to, dst, offset, count, len)?;
        offset += count;
    }
    to.set_times(std::fs::FileTimes::new().set_modified(meta.modified()?))
}

/// 让 `to` 的一段改用 `from` 相同位置的数据块。`size` 是两者共同的文件长度。
pub fn share_range(
    from: &File,
    to: &File,
    to_path: &Path,
    offset: u64,
    count: u64,
    size: u64,
) -> io::Result<()> {
    let cluster = cluster_size(to_path)?.max(1);
    // 末尾分片向上取整到簇边界，内核按文件长度截断。
    let aligned = if offset + count == size {
        count.div_ceil(cluster) * cluster
    } else {
        count
    };
    let request = DUPLICATE_EXTENTS_DATA {
        FileHandle: from.as_raw_handle() as _,
        SourceFileOffset: offset as i64,
        TargetFileOffset: offset as i64,
        ByteCount: aligned as i64,
    };
    ioctl(
        to,
        FSCTL_DUPLICATE_EXTENTS_TO_FILE,
        bytes_of(&request),
        &mut [],
    )
}

/// 非 ReFS 卷不支持查询完整性信息，说明也不支持块克隆，直接返回错误即可。
fn copy_integrity(from: &File, to: &File) -> io::Result<()> {
    // SAFETY: 纯数据结构体，零值合法。
    let mut info: FSCTL_GET_INTEGRITY_INFORMATION_BUFFER = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info);
    // SAFETY: 输出切片正好覆盖 info 的内存，且期间没有其他引用。
    let out = unsafe { std::slice::from_raw_parts_mut((&raw mut info).cast::<u8>(), size) };
    ioctl(from, FSCTL_GET_INTEGRITY_INFORMATION, &[], out)?;
    let set = FSCTL_SET_INTEGRITY_INFORMATION_BUFFER {
        ChecksumAlgorithm: info.ChecksumAlgorithm,
        Reserved: 0,
        Flags: info.Flags,
    };
    ioctl(to, FSCTL_SET_INTEGRITY_INFORMATION, bytes_of(&set), &mut [])
}

pub fn clone_dir(_src: &Path, _dst: &Path) -> Option<io::Result<()>> {
    None
}

/// 按源链接的类型创建链接：junction 仍为 junction，其余按文件或目录符号链接创建。
pub fn make_link(like: &Path, target: &Path, dst: &Path) -> io::Result<()> {
    let ft = like.symlink_metadata()?.file_type();
    if ft.is_symlink_file() {
        return std::os::windows::fs::symlink_file(target, dst);
    }
    if is_junction(like) {
        return create_junction(target, dst);
    }
    std::os::windows::fs::symlink_dir(target, dst)
}

fn is_junction(path: &Path) -> bool {
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
    const MAX_REPARSE: usize = 16 * 1024;
    let Ok(file) = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    else {
        return false;
    };
    let mut buf = vec![0u8; MAX_REPARSE];
    ioctl(&file, FSCTL_GET_REPARSE_POINT, &[], &mut buf).is_ok()
        && buf[..4] == IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes()
}

/// 创建目录联接。目标必须是带盘符的绝对路径。
fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    let plain = strip_verbatim(target);
    let printable: Vec<u16> = plain.as_os_str().encode_wide().collect();
    let substitute: Vec<u16> = r"\??\"
        .encode_utf16()
        .chain(printable.iter().copied())
        .collect();
    let (sub_len, print_len) = (substitute.len() * 2, printable.len() * 2);

    // REPARSE_DATA_BUFFER：8 字节头，8 字节偏移与长度，随后是两个 NUL 结尾的字符串。
    let path_bytes = sub_len + 2 + print_len + 2;
    let mut buf = Vec::with_capacity(16 + path_bytes);
    buf.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend(((8 + path_bytes) as u16).to_le_bytes());
    buf.extend(0u16.to_le_bytes());
    for field in [0, sub_len, sub_len + 2, print_len] {
        buf.extend((field as u16).to_le_bytes());
    }
    for unit in substitute.iter().chain(&[0]).chain(&printable).chain(&[0]) {
        buf.extend(unit.to_le_bytes());
    }

    std::fs::create_dir(link)?;
    let result = OpenOptions::new()
        .access_mode(GENERIC_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(link)
        .and_then(|f| ioctl(&f, FSCTL_SET_REPARSE_POINT, &buf, &mut []));
    if result.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    result
}

fn strip_verbatim(path: &Path) -> PathBuf {
    let mut parts = path.components();
    match parts.next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::VerbatimDisk(letter) => {
                let mut out = PathBuf::from(format!("{}:\\", letter as char));
                out.extend(parts.filter(|c| !matches!(c, Component::RootDir)));
                out
            }
            _ => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

pub fn filesystem_name(path: &Path) -> Option<String> {
    let root = volume_root(path).ok()?;
    let mut name = [0u16; 64];
    // SAFETY: root 以 NUL 结尾；不需要的输出参数按约定传空。
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..end]))
}
