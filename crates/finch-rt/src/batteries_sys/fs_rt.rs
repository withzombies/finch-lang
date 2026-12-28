//! Direct filesystem and temporary resource operations.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Flag, Input, NewBytes, buffer_export};
use finch_abi::ObjHeader;

use crate::batteries::wire::{U8ArrayBuilder, WIRE_OK, alloc_ok_wire};
use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, alloc_err_wire, alloc_u8_array_handle, check_cancel,
    format_hex_128, map_fs_io_error, validate_no_nul, validate_non_empty_path,
};
#[cfg(not(any(miri, kani)))]
use crate::batteries_sys::wire_sys::{
    FS_KIND_DIR, FS_KIND_FILE, FS_KIND_OTHER, FS_KIND_SYMLINK, encode_fs_list_dir,
    encode_fs_metadata_absent, encode_fs_metadata_present,
};

/// Pure validator for temp-name prefix/suffix components (rejects path separators and NUL).
pub(crate) fn validate_temp_affix(affix: &str) -> Result<&str, &'static str> {
    if affix.bytes().any(|b| b == 0 || b == b'/' || b == b'\\') {
        Err("temp prefix/suffix must not contain path separators or NUL")
    } else {
        Ok(affix)
    }
}

pub(crate) fn permissions(mode: i64) -> Result<u32, &'static str> {
    if mode < 0 {
        return Err("invalid negative permissions mode");
    }
    Ok((mode as u32) & 0o7777)
}

/// Both identities must come from open descriptors which remain live
/// through the decision to truncate. This also catches hard-link aliases.
pub(crate) fn distinct_files(source: (u64, u64), dest: (u64, u64)) -> bool {
    source != dest
}

mod directories;
mod glob;
mod handles;
pub(crate) mod packed;
mod roots;
mod tree;
mod writers;

pub use packed::rt_packed_files;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Preserve the original spelling until the component checks are done.
/// Permit a single terminal slash for a directory. Only "." names the root.
pub(crate) fn validate_relative(path: &str, directory: bool) -> Result<&str, &'static str> {
    if directory && path == "." {
        return Ok(path);
    }
    let value = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    if !valid_components(value.as_bytes()) {
        return Err("expected relative path without empty, dot, parent or NUL components");
    }
    Ok(value)
}

/// Validate before normalizing. In particular, "a/../b" is never a
/// permitted spelling for "b". A slash or NUL cannot be part of another
/// UTF-8 scalar, so a byte scan also handles non-ASCII names.
pub(crate) fn valid_components(bytes: &[u8]) -> bool {
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            0 => return false,
            b'/' => {
                if matches!(&bytes[start..i], b"" | b"." | b"..") {
                    return false;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    !matches!(&bytes[start..], b"" | b"." | b"..")
}

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

fn random_128_bytes() -> [u8; 16] {
    let mut buf = [0u8; 16];
    #[cfg(all(feature = "batteries", not(any(miri, kani))))]
    if getrandom::fill(&mut buf).is_ok() {
        return buf;
    }
    #[cfg(not(any(feature = "batteries", miri, kani)))]
    {
        use std::{fs::File, io::Read};
        if let Ok(mut f) = File::open("/dev/urandom")
            && f.read_exact(&mut buf).is_ok()
        {
            return buf;
        }
    }
    // Fallback deterministic-free mix if OS randomness is unavailable.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let lo = (nanos as u64) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let hi = ((nanos >> 64) as u64) ^ pid.rotate_left(17) ^ seq.rotate_left(31);
    buf[0..8].copy_from_slice(&lo.to_be_bytes());
    buf[8..16].copy_from_slice(&hi.to_be_bytes());
    buf
}

type FsResult = Result<Vec<u8>, (u8, String)>;
type FsHandleResult = Result<Handle, (u8, String)>;
type Handle = *mut ObjHeader;

fn invalid(message: &str) -> (u8, String) {
    (FS_ERR_INVALID_INPUT, message.to_owned())
}

fn path(input: Input<'_>) -> Result<&str, (u8, String)> {
    let text = input.text().map_err(|_| invalid("invalid UTF-8 in path"))?;
    validate_non_empty_path(text).map_err(invalid)?;
    Ok(text)
}

fn temp_dir(input: Input<'_>) -> Result<&str, (u8, String)> {
    let text = input.text().map_err(|_| invalid("invalid UTF-8 in path"))?;
    validate_no_nul(text).map_err(invalid)?;
    Ok(text)
}

fn affix(input: Input<'_>) -> Result<&str, (u8, String)> {
    let text = input
        .text()
        .map_err(|_| invalid("invalid UTF-8 in temporary name"))?;
    validate_temp_affix(text).map_err(invalid)
}

fn run(operation: impl FnOnce() -> FsResult) -> Handle {
    complete_operation(|| {
        check_cancel().map_err(map_fs_io_error)?;
        operation()
    })
}

fn run_handle(operation: impl FnOnce() -> FsHandleResult) -> Handle {
    let result = {
        let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
        match check_cancel().map_err(map_fs_io_error) {
            Ok(()) => operation(),
            Err(err) => Err(err),
        }
    };
    match result {
        Ok(handle) => handle,
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

// Closing or discarding must consume the resource even on an expired
// request. Staged publication has its own check right before the rename.
fn complete_operation(operation: impl FnOnce() -> FsResult) -> Handle {
    let result = {
        let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
        operation()
    };
    match result {
        Ok(wire) => alloc_u8_array_handle(&wire),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

#[cfg(not(any(miri, kani)))]
mod os_impl {
    use std::fs::{self, DirBuilder, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use super::*;
    #[cfg(target_os = "linux")]
    use crate::sched::uring_fs;

    #[cfg(target_os = "linux")]
    fn path_to_cstring(p: &str) -> Result<std::ffi::CString, io::Error> {
        std::ffi::CString::new(p)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
    }

    #[cfg(target_os = "linux")]
    fn classify_statx_mode(mode: u32) -> u8 {
        match mode & libc::S_IFMT {
            libc::S_IFLNK => FS_KIND_SYMLINK,
            libc::S_IFREG => FS_KIND_FILE,
            libc::S_IFDIR => FS_KIND_DIR,
            _ => FS_KIND_OTHER,
        }
    }

    fn retry_unique_temp<T>(
        base: &Path,
        collision_msg: &'static str,
        make_name: impl Fn(&str) -> String,
        mut attempt: impl FnMut(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, collision_msg);
        for _ in 0..16 {
            let token = format_hex_128(random_128_bytes());
            let candidate = base.join(make_name(&token));
            match attempt(&candidate) {
                Ok(val) => return Ok(val),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err)
    }

    fn atomic_write_with(
        target: &Path,
        stage_and_publish: impl FnMut(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        retry_unique_temp(
            parent,
            "temp file collision",
            |token| format!(".finch-atomic-{token}.tmp"),
            stage_and_publish,
        )
    }

    #[cfg(target_os = "linux")]
    fn atomic_write_file_uring(target: &Path, data: &[u8]) -> Result<(), io::Error> {
        let target_s = target.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
        })?;
        let c_target = path_to_cstring(target_s)?;
        atomic_write_with(target, |tmp_path| {
            let tmp_s = tmp_path.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
            })?;
            let c_tmp = path_to_cstring(tmp_s)?;
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
            let fd = uring_fs::open_at(&c_tmp, flags, 0o600)?;
            let mut write_res: Result<(), io::Error> = Ok(());
            let mut off = 0usize;
            while off < data.len() {
                match uring_fs::pwrite(fd, &data[off..], off as u64) {
                    Ok(0) => {
                        write_res = Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "short write to atomic temp file",
                        ));
                        break;
                    }
                    Ok(n) => off = off.saturating_add(n),
                    Err(e) => {
                        write_res = Err(e);
                        break;
                    }
                }
            }
            if write_res.is_ok() {
                write_res = uring_fs::fsync(fd);
            }
            let _ = uring_fs::close_fd(fd);
            if let Err(e) = write_res.and_then(|()| uring_fs::rename_at(&c_tmp, &c_target)) {
                let _ = uring_fs::unlink_at(&c_tmp, 0);
                return Err(e);
            }
            Ok(())
        })
    }

    #[cfg(target_os = "linux")]
    fn mkdir_all_uring(path: &Path) -> Result<(), io::Error> {
        let mut cur = PathBuf::new();
        for comp in path.components() {
            cur.push(comp);
            let cur_s = cur.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
            })?;
            if cur_s == "/" {
                continue;
            }
            let c_cur = path_to_cstring(cur_s)?;
            match uring_fs::mkdir_at(&c_cur, 0o777) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if let Ok(stx) = uring_fs::statx_path(&c_cur, true)
                        && (u32::from(stx.stx_mode) & libc::S_IFMT) == libc::S_IFDIR
                    {
                        continue;
                    }
                    // A file on the way is no directory, as `mkdir` itself says.
                    return Err(if cur == path {
                        e
                    } else {
                        io::Error::from_raw_os_error(libc::ENOTDIR)
                    });
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn remove_dir_all_uring(path: &Path) -> Result<(), io::Error> {
        let path_s = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
        })?;
        let c_path = path_to_cstring(path_s)?;
        let stx = uring_fs::statx_path(&c_path, false)?;
        // Like `fs::remove_dir_all`, remove a link itself, and refuse a file.
        match u32::from(stx.stx_mode) & libc::S_IFMT {
            libc::S_IFDIR => {}
            libc::S_IFLNK => return uring_fs::unlink_at(&c_path, 0),
            _ => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
        }
        for item in fs::read_dir(path)? {
            let entry = item?;
            let child = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() && !ft.is_symlink() {
                remove_dir_all_uring(&child)?;
            } else if let Some(cs) = child.to_str() {
                let c_child = path_to_cstring(cs)?;
                uring_fs::unlink_at(&c_child, 0)?;
            } else {
                fs::remove_file(&child)?;
            }
        }
        uring_fs::unlink_at(&c_path, libc::AT_REMOVEDIR)
    }

    fn classify_file_type(ft: fs::FileType) -> u8 {
        if ft.is_symlink() {
            FS_KIND_SYMLINK
        } else if ft.is_file() {
            FS_KIND_FILE
        } else if ft.is_dir() {
            FS_KIND_DIR
        } else {
            FS_KIND_OTHER
        }
    }

    fn path_to_utf8(p: &Path) -> Result<String, (u8, String)> {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| (FS_ERR_OTHER, "path is not valid UTF-8".to_owned()))
    }

    fn atomic_write_file(target: &Path, data: &[u8]) -> Result<(), io::Error> {
        atomic_write_with(target, |tmp_path| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(tmp_path)?;
            let write_res = f.write_all(data).and_then(|()| f.sync_all());
            drop(f);
            if let Err(e) = write_res.and_then(|()| fs::rename(tmp_path, target)) {
                let _ = fs::remove_file(tmp_path);
                return Err(e);
            }
            Ok(())
        })
    }

    pub(super) fn read_bytes(path_a: &str) -> FsHandleResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            let bytes = uring_fs::read_file_bytes(Path::new(path_a)).map_err(map_fs_io_error)?;
            return Ok(alloc_ok_wire(&bytes));
        }
        let mut file = fs::File::open(path_a).map_err(map_fs_io_error)?;
        let cap = file
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0)
            .saturating_add(1);
        let mut out = U8ArrayBuilder::with_capacity(cap);
        out.extend_from_slice(&[WIRE_OK]);
        io::copy(&mut file, &mut out).map_err(map_fs_io_error)?;
        Ok(out.finish())
    }

    pub(super) fn rename(path_a: &str, path_b: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            let c_old = path_to_cstring(path_a).map_err(map_fs_io_error)?;
            let c_new = path_to_cstring(path_b).map_err(map_fs_io_error)?;
            uring_fs::rename_at(&c_old, &c_new).map_err(map_fs_io_error)?;
            return Ok(vec![1u8]);
        }
        fs::rename(path_a, path_b).map_err(map_fs_io_error)?;
        Ok(vec![1u8])
    }

    pub(super) fn copy_file(path_a: &str, path_b: &str) -> FsResult {
        let copied = handles::copy_file(path_a, path_b).map_err(map_fs_io_error)?;
        let mut out = Vec::with_capacity(9);
        out.push(1u8);
        out.extend_from_slice(&copied.to_be_bytes());
        Ok(out)
    }

    pub(super) fn symlink(path_a: &str, path_b: &str) -> FsResult {
        std::os::unix::fs::symlink(path_a, path_b).map_err(map_fs_io_error)?;
        Ok(vec![1u8])
    }

    pub(super) fn read_link(path_a: &str) -> FsHandleResult {
        let target = fs::read_link(path_a).map_err(map_fs_io_error)?;
        let target_s = path_to_utf8(&target)?;
        Ok(alloc_ok_wire(target_s.as_bytes()))
    }

    pub(super) fn canonicalize(path_a: &str) -> FsHandleResult {
        let canon = fs::canonicalize(path_a).map_err(map_fs_io_error)?;
        let canon_s = path_to_utf8(&canon)?;
        Ok(alloc_ok_wire(canon_s.as_bytes()))
    }

    pub(super) fn list_dir(path_a: &str) -> FsResult {
        let rd = fs::read_dir(path_a).map_err(map_fs_io_error)?;
        let mut entries: Vec<(u8, String)> = Vec::new();
        for item in rd {
            let entry = item.map_err(map_fs_io_error)?;
            let name = entry
                .file_name()
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| {
                    (
                        FS_ERR_OTHER,
                        "directory entry name is not valid UTF-8".to_owned(),
                    )
                })?;
            let kind = match fs::symlink_metadata(entry.path()) {
                Ok(meta) => classify_file_type(meta.file_type()),
                Err(_) => match entry.file_type() {
                    Ok(ft) => classify_file_type(ft),
                    Err(_) => FS_KIND_OTHER,
                },
            };
            entries.push((kind, name));
        }
        entries.sort_by(|a, b| a.1.cmp(&b.1));
        encode_fs_list_dir(&entries).map_err(|m| (FS_ERR_OTHER, m.to_owned()))
    }

    pub(super) fn set_permissions(path_a: &str, mode: u32) -> FsResult {
        let perms = fs::Permissions::from_mode(mode);
        fs::set_permissions(path_a, perms).map_err(map_fs_io_error)?;
        Ok(vec![1u8])
    }

    pub(super) fn system_temp_dir() -> FsHandleResult {
        let tmp = std::env::temp_dir();
        let s = path_to_utf8(&tmp)?;
        Ok(alloc_ok_wire(s.as_bytes()))
    }

    pub(super) fn write_bytes(path: &str, data: &[u8]) -> FsResult {
        let target = Path::new(path);
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            uring_fs::write_file_bytes(
                target,
                data,
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o666,
            )
            .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::write(target, data).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn append_bytes(path: &str, data: &[u8]) -> FsResult {
        let target = Path::new(path);
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            uring_fs::write_file_bytes(
                target,
                data,
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                0o666,
            )
            .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(target)
            .and_then(|mut file| file.write_all(data))
            .map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn write_atomic(path: &str, data: &[u8]) -> FsResult {
        let target = Path::new(path);
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            atomic_write_file_uring(target, data).map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        atomic_write_file(target, data).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn create_file(path: &str, data: &[u8]) -> FsResult {
        let target = Path::new(path);
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            uring_fs::write_file_bytes(
                target,
                data,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o666,
            )
            .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .and_then(|mut file| file.write_all(data))
            .map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn create_dir(path: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            path_to_cstring(path)
                .and_then(|c| uring_fs::mkdir_at(&c, 0o777))
                .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::create_dir(path).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn create_dir_all(path: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            mkdir_all_uring(Path::new(path)).map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::create_dir_all(path).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn remove_file(path: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            path_to_cstring(path)
                .and_then(|c| uring_fs::unlink_at(&c, 0))
                .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::remove_file(path).map_err(|error| {
            // POSIX lets `unlink` say EPERM for a directory, and macOS does. Linux says EISDIR.
            let is_directory = error.raw_os_error() == Some(libc::EPERM)
                && fs::symlink_metadata(path).is_ok_and(|found| found.is_dir());
            map_fs_io_error(if is_directory {
                io::Error::from_raw_os_error(libc::EISDIR)
            } else {
                error
            })
        })?;
        Ok(vec![1])
    }

    pub(super) fn remove_dir(path: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            path_to_cstring(path)
                .and_then(|c| uring_fs::unlink_at(&c, libc::AT_REMOVEDIR))
                .map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::remove_dir(path).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    pub(super) fn remove_dir_all(path: &str) -> FsResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            remove_dir_all_uring(Path::new(path)).map_err(map_fs_io_error)?;
            return Ok(vec![1]);
        }
        fs::remove_dir_all(path).map_err(map_fs_io_error)?;
        Ok(vec![1])
    }

    fn metadata_for(path_a: &str, follow: bool) -> FsHandleResult {
        #[cfg(target_os = "linux")]
        if uring_fs::is_available() {
            let c_path = path_to_cstring(path_a).map_err(map_fs_io_error)?;
            return match uring_fs::statx_path(&c_path, follow) {
                Ok(stx) => {
                    let mode = u32::from(stx.stx_mode);
                    let kind = classify_statx_mode(mode);
                    Ok(alloc_u8_array_handle(&encode_fs_metadata_present(
                        kind,
                        stx.stx_size,
                        mode,
                        stx.stx_mtime.tv_sec,
                        stx.stx_mtime.tv_nsec,
                    )))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    Ok(alloc_u8_array_handle(&encode_fs_metadata_absent()))
                }
                Err(e) => Err(map_fs_io_error(e)),
            };
        }
        let meta_res = if follow {
            fs::metadata(path_a)
        } else {
            fs::symlink_metadata(path_a)
        };
        match meta_res {
            Ok(meta) => {
                let kind = classify_file_type(meta.file_type());
                let size = meta.len();
                let mode = meta.mode();
                let mtime_sec = meta.mtime();
                let mtime_nsec = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
                Ok(alloc_u8_array_handle(&encode_fs_metadata_present(
                    kind, size, mode, mtime_sec, mtime_nsec,
                )))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(alloc_u8_array_handle(&encode_fs_metadata_absent()))
            }
            Err(e) => Err(map_fs_io_error(e)),
        }
    }

    pub(super) fn metadata(name: &str) -> FsHandleResult {
        metadata_for(name, true)
    }

    pub(super) fn symlink_metadata(name: &str) -> FsHandleResult {
        metadata_for(name, false)
    }

    fn create_temp(
        dir: &str,
        prefix: &str,
        suffix: &str,
        create: impl Fn(&Path) -> io::Result<()>,
    ) -> FsHandleResult {
        let base: PathBuf = if dir.is_empty() {
            std::env::temp_dir()
        } else {
            let p = PathBuf::from(dir);
            if p.is_absolute() {
                p
            } else if let Ok(cwd) = std::env::current_dir() {
                cwd.join(p)
            } else {
                p
            }
        };

        let candidate = retry_unique_temp(
            &base,
            "temp collision",
            |token| format!("{prefix}{token}{suffix}"),
            |candidate| create(candidate).map(|()| candidate.to_path_buf()),
        )
        .map_err(map_fs_io_error)?;
        let created_s = path_to_utf8(&candidate)?;
        Ok(alloc_ok_wire(created_s.as_bytes()))
    }

    pub(super) fn create_temp_dir(dir: &str, prefix: &str) -> FsHandleResult {
        create_temp(dir, prefix, "", |candidate| {
            DirBuilder::new().mode(0o700).create(candidate)
        })
    }

    pub(super) fn create_temp_file(dir: &str, prefix: &str, suffix: &str) -> FsHandleResult {
        create_temp(dir, prefix, suffix, |candidate| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(candidate)
                .map(|_| ())
        })
    }
}

#[cfg(any(miri, kani))]
mod os_impl {
    use super::*;

    macro_rules! unavailable {
        ($name:ident($($arg:ty),*)) => {
            pub(super) fn $name($(_: $arg),*) -> FsResult {
                Err((FS_ERR_OTHER, "fs OS syscall unavailable under Miri/Kani".to_owned()))
            }
        };
    }

    macro_rules! unavailable_handle {
        ($name:ident($($arg:ty),*)) => {
            pub(super) fn $name($(_: $arg),*) -> FsHandleResult {
                Err((FS_ERR_OTHER, "fs OS syscall unavailable under Miri/Kani".to_owned()))
            }
        };
    }

    unavailable_handle!(read_bytes(&str));
    unavailable!(rename(&str, &str));
    unavailable!(copy_file(&str, &str));
    unavailable!(symlink(&str, &str));
    unavailable_handle!(read_link(&str));
    unavailable_handle!(canonicalize(&str));
    unavailable!(list_dir(&str));
    unavailable!(set_permissions(&str, u32));
    unavailable_handle!(system_temp_dir());
    unavailable!(write_bytes(&str, &[u8]));
    unavailable!(append_bytes(&str, &[u8]));
    unavailable!(write_atomic(&str, &[u8]));
    unavailable!(create_file(&str, &[u8]));
    unavailable!(create_dir(&str));
    unavailable!(create_dir_all(&str));
    unavailable!(remove_file(&str));
    unavailable!(remove_dir(&str));
    unavailable!(remove_dir_all(&str));
    unavailable_handle!(metadata(&str));
    unavailable_handle!(symlink_metadata(&str));
    unavailable_handle!(create_temp_dir(&str, &str));
    unavailable_handle!(create_temp_file(&str, &str, &str));
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_read_bytes(path_a: raw_text) -> NewBytes => read_bytes;
}

fn read_bytes(path_a: Input<'_>) -> Handle {
    run_handle(|| os_impl::read_bytes(path(path_a)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_rename(path_a: raw_text, path_b: raw_text) -> NewBytes => rename;
}

fn rename(path_a: Input<'_>, path_b: Input<'_>) -> Handle {
    run(|| os_impl::rename(path(path_a)?, path(path_b)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_copy_file(path_a: raw_text, path_b: raw_text) -> NewBytes => copy_file;
}

fn copy_file(path_a: Input<'_>, path_b: Input<'_>) -> Handle {
    run(|| os_impl::copy_file(path(path_a)?, path(path_b)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_symlink(path_a: raw_text, path_b: raw_text) -> NewBytes => symlink;
}

fn symlink(path_a: Input<'_>, path_b: Input<'_>) -> Handle {
    run(|| os_impl::symlink(path(path_a)?, path(path_b)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_read_link(path_a: raw_text) -> NewBytes => read_link;
}

fn read_link(path_a: Input<'_>) -> Handle {
    run_handle(|| os_impl::read_link(path(path_a)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_canonicalize(path_a: raw_text) -> NewBytes => canonicalize;
}

fn canonicalize(path_a: Input<'_>) -> Handle {
    run_handle(|| os_impl::canonicalize(path(path_a)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_list_dir(path_a: raw_text) -> NewBytes => list_dir;
}

fn list_dir(path_a: Input<'_>) -> Handle {
    run(|| os_impl::list_dir(path(path_a)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_set_permissions(path_a: raw_text, mode: i64) -> NewBytes => set_permissions;
}

fn set_permissions(path_a: Input<'_>, mode: i64) -> Handle {
    run(|| os_impl::set_permissions(path(path_a)?, permissions(mode).map_err(invalid)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_system_temp_dir() -> NewBytes => system_temp_dir;
}

fn system_temp_dir() -> Handle {
    run_handle(os_impl::system_temp_dir)
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_write_bytes(name: raw_text, data: bytes) -> NewBytes => write_bytes;
}

fn write_bytes(name: Input<'_>, data: &[u8]) -> Handle {
    run(|| os_impl::write_bytes(path(name)?, data))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_append_bytes(name: raw_text, data: bytes) -> NewBytes => append_bytes;
}

fn append_bytes(name: Input<'_>, data: &[u8]) -> Handle {
    run(|| os_impl::append_bytes(path(name)?, data))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_write_atomic(name: raw_text, data: bytes) -> NewBytes => write_atomic;
}

fn write_atomic(name: Input<'_>, data: &[u8]) -> Handle {
    run(|| os_impl::write_atomic(path(name)?, data))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_create_file(name: raw_text, data: bytes) -> NewBytes => create_file;
}

fn create_file(name: Input<'_>, data: &[u8]) -> Handle {
    run(|| os_impl::create_file(path(name)?, data))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_create_dir(name: raw_text) -> NewBytes => create_dir;
}

fn create_dir(name: Input<'_>) -> Handle {
    run(|| os_impl::create_dir(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_create_dir_all(name: raw_text) -> NewBytes => create_dir_all;
}

fn create_dir_all(name: Input<'_>) -> Handle {
    run(|| os_impl::create_dir_all(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_remove_file(name: raw_text) -> NewBytes => remove_file;
}

fn remove_file(name: Input<'_>) -> Handle {
    run(|| os_impl::remove_file(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_remove_dir(name: raw_text) -> NewBytes => remove_dir;
}

fn remove_dir(name: Input<'_>) -> Handle {
    run(|| os_impl::remove_dir(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_remove_dir_all(name: raw_text) -> NewBytes => remove_dir_all;
}

fn remove_dir_all(name: Input<'_>) -> Handle {
    run(|| os_impl::remove_dir_all(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_metadata(name: raw_text) -> NewBytes => metadata;
}

fn metadata(name: Input<'_>) -> Handle {
    run_handle(|| os_impl::metadata(path(name)?))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_symlink_metadata(name: raw_text) -> NewBytes => symlink_metadata;
}

fn symlink_metadata(name: Input<'_>) -> Handle {
    run_handle(|| os_impl::symlink_metadata(path(name)?))
}

buffer_export! {
    #[builtin("fs", "tempfile", Blocking)]
    fn rt_fs_create_temp_dir(dir: raw_text, prefix: raw_text) -> NewBytes => create_temp_dir;
}

fn create_temp_dir(dir: Input<'_>, prefix: Input<'_>) -> Handle {
    run_handle(|| os_impl::create_temp_dir(temp_dir(dir)?, affix(prefix)?))
}

buffer_export! {
    #[builtin("tempfile", Blocking)]
    fn rt_fs_create_temp_file(
        dir: raw_text,
        prefix: raw_text,
        suffix: raw_text,
    ) -> NewBytes => create_temp_file;
}

fn create_temp_file(dir: Input<'_>, prefix: Input<'_>, suffix: Input<'_>) -> Handle {
    run_handle(|| os_impl::create_temp_file(temp_dir(dir)?, affix(prefix)?, affix(suffix)?))
}

buffer_export! {
    #[builtin("tempfile", Cleanup)]
    fn rt_fs_dispose_file(name: raw_text) -> i64 => dispose_file;
}

fn dispose_file(name: Input<'_>) -> i64 {
    if let Ok(name) = path(name) {
        let owned = name.to_owned();
        super::dispose::defer(move || {
            let _ = os_impl::remove_file(&owned);
        });
    }
    0
}

buffer_export! {
    #[builtin("fs", "tempfile", Cleanup)]
    fn rt_fs_dispose_dir_all(name: raw_text) -> i64 => dispose_dir_all;
}

fn dispose_dir_all(name: Input<'_>) -> i64 {
    if let Ok(name) = path(name) {
        let owned = name.to_owned();
        super::dispose::defer(move || {
            let _ = os_impl::remove_dir_all(&owned);
        });
    }
    0
}

// Every operation owns one typed C entry point. The registry holds only
// operating-system resources. The Finch Root object owns the registration.
fn native_payload(bytes: std::io::Result<Vec<u8>>) -> FsResult {
    bytes.map_err(map_fs_io_error)
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_open_root(name: raw_text) -> NewBytes => open_root;
}

fn open_root(name: Input<'_>) -> Handle {
    run(|| {
        let id = roots::register(path(name)?).map_err(map_fs_io_error)?;
        let mut result = vec![1];
        result.extend_from_slice(&id.to_be_bytes());
        Ok(result)
    })
}

buffer_export! {
    #[builtin("fs", Cleanup)]
    fn rt_fs_dispose_root(id: i64) -> i64 => dispose_root;
}

fn dispose_root(id: i64) -> i64 {
    super::dispose::defer(move || roots::release(id));
    0
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_open_input(
        id: i64,
        name: raw_text,
        token: raw_text,
    ) -> NewBytes => root_open_input;
}
fn root_open_input(id: i64, name: Input<'_>, token: Input<'_>) -> Handle {
    run(|| {
        let expected = token.text().map_err(|_| invalid("invalid file token"))?;
        let handle = roots::open_input(id, path(name)?, expected).map_err(map_fs_io_error)?;
        let mut result = vec![1];
        result.extend_from_slice(&handle.to_be_bytes());
        Ok(result)
    })
}

buffer_export! {
    /// Up to `limit` bytes of a packed file, from `from`. `table` is an index into the
    /// list of [`rt_packed_files`].
    #[builtin("fs", Blocking)]
    fn rt_fs_packed_bytes(
        table: i64,
        name: raw_text,
        from: i64,
        limit: i64,
    ) -> NewBytes => packed_bytes;
}
fn packed_bytes(table: i64, name: Input<'_>, from: i64, limit: i64) -> Handle {
    run_handle(|| packed::bytes(packed::table(table), path(name)?, from, limit))
}

buffer_export! {
    /// The entries of a packed folder. An empty name is the whole table.
    #[builtin("fs", Blocking)]
    fn rt_fs_packed_list(table: i64, name: raw_text) -> NewBytes => packed_list;
}
fn packed_list(table: i64, name: Input<'_>) -> Handle {
    run(|| packed::list(packed::table(table), temp_dir(name)?))
}

buffer_export! {
    /// What a packed table has under a name. An empty name is the whole table.
    #[builtin("fs", Blocking)]
    fn rt_fs_packed_metadata(table: i64, name: raw_text) -> NewBytes => packed_metadata;
}
fn packed_metadata(table: i64, name: Input<'_>) -> Handle {
    run(|| packed::metadata(packed::table(table), temp_dir(name)?).map(Vec::from))
}

/// The file behind an input of `rt_fs_root_open_input`, for `fs.SharedFile`.
pub(crate) fn take_input(id: i64) -> Option<std::fs::File> {
    roots::take_input(id)
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_read_chunk(id: i64) -> NewBytes => read_chunk;
}
fn read_chunk(id: i64) -> Handle {
    run(|| native_payload(roots::read_chunk(id)))
}

buffer_export! {
    #[builtin("fs", Cleanup)]
    fn rt_fs_dispose_input(id: i64) -> i64 => dispose_input;
}
fn dispose_input(id: i64) -> i64 {
    super::dispose::defer(move || roots::release_input(id));
    0
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_read_bytes(id: i64, name: raw_text) -> NewBytes => root_read;
}
fn root_read(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(roots::read(id, path(name)?)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_read_dir(id: i64, name: raw_text) -> NewBytes => root_list;
}
fn root_list(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(roots::list(id, path(name)?)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_metadata(id: i64, name: raw_text) -> NewBytes => root_metadata;
}
fn root_metadata(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(roots::metadata(id, path(name)?).map(Vec::from)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_create_dirs(id: i64, name: raw_text) -> NewBytes => root_dirs;
}
fn root_dirs(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(roots::create_dirs(id, path(name)?).map(|_| vec![1])))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_create_new(
        id: i64,
        name: raw_text,
        data: bytes,
        parents: flag,
    ) -> NewBytes => root_create;
}
fn root_create(id: i64, name: Input<'_>, data: &[u8], parents: u8) -> Handle {
    run(|| {
        native_payload(roots::write(id, path(name)?, data, parents != 0, false).map(|_| vec![1]))
    })
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_write_atomic(
        id: i64,
        name: raw_text,
        data: bytes,
        parents: flag,
    ) -> NewBytes => root_atomic;
}
fn root_atomic(id: i64, name: Input<'_>, data: &[u8], parents: u8) -> Handle {
    run(|| native_payload(roots::write(id, path(name)?, data, parents != 0, true).map(|_| vec![1])))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_walk_dir(name: raw_text) -> NewBytes => walk_dir;
}
fn walk_dir(name: Input<'_>) -> Handle {
    run(|| {
        native_payload(
            roots::open_directory(path(name)?).and_then(|dir| roots::encoded_directory(&dir)),
        )
    })
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_disk_usage(name: raw_text) -> NewBytes => disk_usage;
}
fn disk_usage(name: Input<'_>) -> Handle {
    run(|| native_payload(roots::disk_usage(path(name)?)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_remove_file(id: i64, name: raw_text) -> NewBytes => root_remove_file;
}
fn root_remove_file(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(directories::remove_file(id, path(name)?).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_remove_matching(
        id: i64,
        name: raw_text,
        token: raw_text,
    ) -> NewBytes => root_remove_matching;
}
fn root_remove_matching(id: i64, name: Input<'_>, token: Input<'_>) -> Handle {
    run(|| {
        let token = token.text().map_err(|_| invalid("invalid file token"))?;
        native_payload(directories::remove_matching(id, path(name)?, Some(token)).map(|()| vec![1]))
    })
}

fn file_token_payload(token: std::io::Result<String>) -> FsResult {
    let mut wire = vec![1];
    wire.extend_from_slice(token.map_err(map_fs_io_error)?.as_bytes());
    Ok(wire)
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_root_file_token(id: i64, name: raw_text) -> NewBytes => root_file_token;
}
fn root_file_token(id: i64, name: Input<'_>) -> Handle {
    run(|| file_token_payload(roots::file_token(id, path(name)?)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_file_token(id: i64) -> NewBytes => output_file_token;
}
fn output_file_token(id: i64) -> Handle {
    run(|| file_token_payload(writers::file_token(id)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_stage_directory(id: i64, name: raw_text) -> NewBytes => stage_directory;
}
fn stage_directory(id: i64, name: Input<'_>) -> Handle {
    run(|| native_payload(directories::stage(id, path(name)?)))
}

buffer_export! {
    #[builtin("fs", Release)]
    fn rt_fs_directory_finish(id: i64) -> NewBytes => directory_finish;
}
fn directory_finish(id: i64) -> Handle {
    complete_operation(|| native_payload(directories::complete(id, true).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Release)]
    fn rt_fs_directory_discard(id: i64) -> NewBytes => directory_discard;
}
fn directory_discard(id: i64) -> Handle {
    complete_operation(|| native_payload(directories::complete(id, false).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Cleanup)]
    fn rt_fs_directory_abandon(id: i64) -> i64 => directory_abandon;
}
fn directory_abandon(id: i64) -> i64 {
    directories::abandon(id);
    0
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_stage_file(
        id: i64,
        name: raw_text,
        parents: flag,
        exclusive: flag,
    ) -> NewBytes => stage_file;
}

fn stage_file(id: i64, name: Input<'_>, parents: u8, exclusive: u8) -> Handle {
    run(|| {
        native_payload(writers::stage(
            id,
            path(name)?,
            parents != 0,
            exclusive != 0,
        ))
    })
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_write(id: i64, chunk: bytes) -> NewBytes => output_write;
}

fn output_write(id: i64, chunk: &[u8]) -> Handle {
    run(|| native_payload(writers::write(id, chunk).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Release)]
    fn rt_fs_output_finish(id: i64) -> NewBytes => output_finish;
}

fn output_finish(id: i64) -> Handle {
    complete_operation(|| native_payload(writers::complete(id, true).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Release)]
    fn rt_fs_output_discard(id: i64) -> NewBytes => output_discard;
}

fn output_discard(id: i64) -> Handle {
    complete_operation(|| native_payload(writers::complete(id, false).map(|()| vec![1])))
}

buffer_export! {
    #[builtin("fs", Cleanup)]
    fn rt_fs_output_abandon(id: i64) -> i64 => output_abandon;
}

fn output_abandon(id: i64) -> i64 {
    writers::abandon(id);
    0
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_create_new(name: raw_text) -> NewBytes => output_create_new;
}

fn output_create_new(name: Input<'_>) -> Handle {
    run(|| native_payload(writers::open(path(name)?, writers::ModeOfWrite::CreateNew)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_truncate(name: raw_text) -> NewBytes => output_truncate;
}

fn output_truncate(name: Input<'_>) -> Handle {
    run(|| native_payload(writers::open(path(name)?, writers::ModeOfWrite::Truncate)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_append(name: raw_text) -> NewBytes => output_append;
}

fn output_append(name: Input<'_>) -> Handle {
    run(|| native_payload(writers::open(path(name)?, writers::ModeOfWrite::Append)))
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_output_replace(name: raw_text) -> NewBytes => output_replace;
}

fn output_replace(name: Input<'_>) -> Handle {
    run(|| native_payload(writers::open(path(name)?, writers::ModeOfWrite::Replace)))
}

buffer_export! {
    #[builtin("fs", Allocate)]
    fn rt_fs_glob_match(pattern: text_bytes, name: text_bytes) -> Flag => glob_match;
}

fn glob_match(pattern: &[u8], name: &[u8]) -> u8 {
    match (std::str::from_utf8(pattern), std::str::from_utf8(name)) {
        (Ok(pattern), Ok(name)) => u8::from(glob::Pattern::new(pattern).matches(name)),
        _ => 0,
    }
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_copy_tree(
        source: raw_text,
        destination: raw_text,
        ignoring: raw_text,
    ) -> NewBytes => copy_tree;
}

fn copy_tree(source: Input<'_>, destination: Input<'_>, ignoring: Input<'_>) -> Handle {
    run(|| {
        let patterns = ignoring
            .text()
            .map_err(|_| invalid("invalid UTF-8 in ignore list"))?;
        native_payload(
            tree::copy_tree(path(source)?, path(destination)?, patterns).map(tree::CopyStats::wire),
        )
    })
}

buffer_export! {
    #[builtin("fs", Blocking)]
    fn rt_fs_move(
        source: raw_text,
        destination: raw_text,
        allow_copy: flag,
    ) -> NewBytes => move_path;
}

fn move_path(source: Input<'_>, destination: Input<'_>, allow_copy: u8) -> Handle {
    run(
        || match tree::move_path(path(source)?, path(destination)?, allow_copy != 0) {
            Ok(()) => Ok(vec![1]),
            Err(tree::MoveError::Before(error)) => Err(map_fs_io_error(error)),
            Err(tree::MoveError::After(error)) => {
                Err((super::wire_sys::FS_ERR_SOURCE_CLEANUP, error.to_string()))
            }
        },
    )
}
