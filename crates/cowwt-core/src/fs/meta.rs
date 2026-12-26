//! macOS：把目标文件的扩展属性、ACL、权限、标志与时间完整地搬到克隆上，并核对结果。

use super::FileId;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use xxhash_rust::xxh3::Xxh3;

const ACL_TYPE_EXTENDED: c_int = 0x100;
const COPYFILE_METADATA: u32 = 0b111;
const ATTR_CMN_CRTIME: u32 = 0x200;
const ATTR_CMN_MODTIME: u32 = 0x400;
/// setuid 与 setgid。
const SPECIAL: u32 = 0o6000;
/// 由系统写入和维护，用户无法设置，不参与比较。
const SYSTEM_OWNED: &[u8] = b"com.apple.provenance";

extern "C" {
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    fn acl_to_text(acl: *mut c_void, len: *mut isize) -> *mut c_char;
    fn acl_free(obj: *mut c_void) -> c_int;
    fn acl_init(count: c_int) -> *mut c_void;
    fn acl_set_link_np(path: *const c_char, kind: c_int, acl: *mut c_void) -> c_int;
}

/// 去掉 ACL，不跟随链接。只用于即将删除的私有文件：其中可能有“禁止删除”的条目。
pub(super) fn clear_acl(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: 路径以 NUL 结尾；空 ACL 检查过空指针，并释放一次。
    unsafe {
        let acl = acl_init(0);
        if acl.is_null() {
            return Err(io::Error::last_os_error());
        }
        let result = check(acl_set_link_np(path.as_ptr(), ACL_TYPE_EXTENDED, acl));
        acl_free(acl);
        match result {
            // 符号链接，以及不支持 ACL 的文件系统：本来就没有。
            Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(()),
            other => other.map(drop),
        }
    }
}

/// “已锁定”与“只能追加”：带着它们的文件不能改名、删除，克隆会把它们一并带过来。
pub const LOCKED: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;

/// 去掉 [`LOCKED`]，不跟随链接。只用于即将删除的私有文件，或自己刚做出来的副本。
pub(super) fn unlock(path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    use std::os::macos::fs::MetadataExt;
    let flags = meta.st_flags();
    if flags & LOCKED == 0 {
        return Ok(());
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: 路径以 NUL 结尾。
    check(unsafe { libc::lchflags(path.as_ptr(), flags & !LOCKED) }).map(drop)
}

fn check(rc: impl Into<i64>) -> io::Result<usize> {
    let rc = rc.into();
    usize::try_from(rc).map_err(|_| io::Error::last_os_error())
}

fn attribute_names(file: &File) -> io::Result<Vec<Vec<u8>>> {
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: 传入空缓冲区只查询所需长度。
        let len = check(unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) } as i64)?;
        let mut buf = vec![0u8; len];
        // SAFETY: 缓冲区长度如实传入。
        let got = unsafe { libc::flistxattr(fd, buf.as_mut_ptr().cast(), len, 0) };
        match check(got as i64) {
            Ok(n) => {
                let names = buf[..n].split(|&b| b == 0);
                let mut out: Vec<_> = names
                    .filter(|s| !s.is_empty() && *s != SYSTEM_OWNED)
                    .map(|s| [s, b"\0"].concat())
                    .collect();
                out.sort();
                return Ok(out);
            }
            // 两次调用之间又新增了属性。
            Err(e) if e.raw_os_error() == Some(libc::ERANGE) => {}
            Err(e) => return Err(e),
        }
    }
}

fn attribute(file: &File, name: &[u8]) -> io::Result<Vec<u8>> {
    let (fd, name) = (file.as_raw_fd(), name.as_ptr().cast());
    // SAFETY: name 以 NUL 结尾；空缓冲区只查询长度。
    let len = check(unsafe { libc::fgetxattr(fd, name, std::ptr::null_mut(), 0, 0, 0) } as i64)?;
    let mut buf = vec![0u8; len];
    // SAFETY: 缓冲区长度如实传入。
    let n = check(unsafe { libc::fgetxattr(fd, name, buf.as_mut_ptr().cast(), len, 0, 0) } as i64)?;
    buf.truncate(n);
    Ok(buf)
}

fn acl(file: &File) -> Vec<u8> {
    // SAFETY: 返回的两个对象都检查过空指针，并各自释放一次。
    unsafe {
        let acl = acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            return Vec::new();
        }
        let text = acl_to_text(acl, std::ptr::null_mut());
        let mut out = Vec::new();
        if !text.is_null() {
            out = CStr::from_ptr(text).to_bytes().to_vec();
            acl_free(text.cast());
        }
        acl_free(acl);
        out
    }
}

/// 文件带有 ACL；读不了时按有处理。
pub fn has_acl(path: &Path) -> bool {
    super::open_nofollow(path).map_or(true, |file| !acl(&file).is_empty())
}

/// 完整的权限位。[`FileId`] 不含 setuid 与 setgid。
fn mode(file: &File) -> io::Result<u32> {
    Ok(file.metadata()?.permissions().mode() & 0o7777)
}

/// 扩展属性、ACL 与特殊权限位的摘要。
pub fn digest(file: &File) -> io::Result<u128> {
    let mut h = Xxh3::new();
    for name in attribute_names(file)? {
        let value = attribute(file, &name)?;
        h.update(&name);
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(&value);
    }
    h.update(b"\0acl\0");
    h.update(&acl(file));
    h.update(&(mode(file)? & SPECIAL).to_le_bytes());
    Ok(h.digest128())
}

/// 用 `from` 的元数据整个替换 `to` 的，返回 `to` 此刻的身份与属性摘要。
/// 有任何一项没能原样搬过去就返回错误。
pub fn replace(from: &File, from_id: &FileId, to: &File) -> io::Result<(FileId, u128)> {
    let fd = to.as_raw_fd();
    let wanted = digest(from)?;
    // 绝大多数文件两端都没有扩展属性和 ACL，不需要搬运。
    if digest(to)? != wanted {
        for name in attribute_names(to)? {
            // SAFETY: name 以 NUL 结尾。
            check(unsafe { libc::fremovexattr(fd, name.as_ptr().cast(), 0) })?;
        }
        // SAFETY: 两个描述符有效；不使用状态对象。
        check(unsafe {
            libc::fcopyfile(
                from.as_raw_fd(),
                fd,
                std::ptr::null_mut(),
                COPYFILE_METADATA,
            )
        })?;
    }
    let now = FileId::of(to)?;
    if (now.uid, now.gid) != (from_id.uid, from_id.gid) {
        // SAFETY: 描述符有效。
        check(unsafe { libc::fchown(fd, from_id.uid, from_id.gid) })?;
    }
    // 更换属主会清除 setuid 等位，因此权限在它之后。
    let full = mode(from)?;
    if mode(to)? != full {
        // SAFETY: 描述符有效。
        check(unsafe { libc::fchmod(fd, full as libc::mode_t) })?;
    }
    if now.flags != from_id.flags {
        // SAFETY: 描述符有效。
        check(unsafe { libc::fchflags(fd, from_id.flags) })?;
    }
    // 单独设置修改时间可能反过来提前创建时间，因此两者一次写入。
    let mut list = libc::attrlist {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_CRTIME | ATTR_CMN_MODTIME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut times = [from_id.created, from_id.mtime].map(|nanos| libc::timespec {
        tv_sec: nanos.div_euclid(1_000_000_000),
        tv_nsec: nanos.rem_euclid(1_000_000_000),
    });
    // SAFETY: 缓冲区依次是属性列表中的两个 timespec，长度与之一致。
    check(unsafe {
        libc::fsetattrlist(
            fd,
            (&raw mut list).cast(),
            (&raw mut times).cast(),
            std::mem::size_of_val(&times),
            0,
        )
    })?;
    let attributes = digest(to)?;
    let id = FileId::of(to)?;
    let expected = FileId {
        dev: id.dev,
        ino: id.ino,
        ctime: id.ctime,
        ..*from_id
    };
    if id != expected || attributes != wanted {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok((id, attributes))
}
