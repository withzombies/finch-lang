//! Native OS filesystem & tempfile runtime (`rt_batt_fs_op`).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, FS_KIND_FILE, alloc_err_wire, alloc_ok_wire,
    alloc_u8_array_handle, encode_fs_list_dir, encode_fs_metadata_absent,
    encode_fs_metadata_present, format_hex_128, read_bytes_handle, read_string_handle,
    validate_no_nul, validate_non_empty_path,
};
#[cfg(not(any(miri, kani)))]
use crate::batteries_sys::wire_sys::{FS_KIND_DIR, FS_KIND_OTHER, FS_KIND_SYMLINK, fs_error_code};

pub(crate) const FS_OP_READ_BYTES: i64 = 1;
pub(crate) const FS_OP_WRITE_BYTES: i64 = 2;
pub(crate) const FS_OP_METADATA: i64 = 3;
pub(crate) const FS_OP_MKDIR: i64 = 4;
pub(crate) const FS_OP_REMOVE: i64 = 5;
pub(crate) const FS_OP_RENAME: i64 = 6;
pub(crate) const FS_OP_COPY_FILE: i64 = 7;
pub(crate) const FS_OP_SYMLINK: i64 = 8;
pub(crate) const FS_OP_READ_LINK: i64 = 9;
pub(crate) const FS_OP_CANONICALIZE: i64 = 10;
pub(crate) const FS_OP_LIST_DIR: i64 = 11;
pub(crate) const FS_OP_SET_PERMISSIONS: i64 = 12;
pub(crate) const FS_OP_SYSTEM_TEMP_DIR: i64 = 13;
pub(crate) const FS_OP_CREATE_TEMP: i64 = 14;

/// Pure validator for temp-name prefix/suffix components (rejects path separators and NUL).
pub(crate) fn validate_temp_affix(affix: &str) -> Result<&str, &'static str> {
    if affix.bytes().any(|b| b == 0 || b == b'/' || b == b'\\') {
        Err("temp prefix/suffix must not contain path separators or NUL")
    } else {
        Ok(affix)
    }
}

/// Pure validator for `rt_batt_fs_op` operation & flag combinations.
pub(crate) const fn validate_fs_op_flags(op: i64, flags: i64) -> Result<(), &'static str> {
    match op {
        FS_OP_READ_BYTES
        | FS_OP_RENAME
        | FS_OP_COPY_FILE
        | FS_OP_SYMLINK
        | FS_OP_READ_LINK
        | FS_OP_CANONICALIZE
        | FS_OP_LIST_DIR
        | FS_OP_SYSTEM_TEMP_DIR => Ok(()),
        FS_OP_WRITE_BYTES => {
            if matches!(flags, 0..=3) {
                Ok(())
            } else {
                Err("invalid write_bytes flags")
            }
        }
        FS_OP_METADATA => {
            if matches!(flags, 0 | 1) {
                Ok(())
            } else {
                Err("invalid metadata flags")
            }
        }
        FS_OP_MKDIR => {
            if matches!(flags, 0 | 1) {
                Ok(())
            } else {
                Err("invalid mkdir flags")
            }
        }
        FS_OP_REMOVE => {
            if matches!(flags, 0..=2) {
                Ok(())
            } else {
                Err("invalid remove flags")
            }
        }
        FS_OP_SET_PERMISSIONS => {
            if flags >= 0 {
                Ok(())
            } else {
                Err("invalid negative permissions mode")
            }
        }
        FS_OP_CREATE_TEMP => {
            if matches!(flags, 0 | 1) {
                Ok(())
            } else {
                Err("invalid create_temp flags")
            }
        }
        _ => Err("unknown fs operation"),
    }
}

#[cfg(not(any(miri, kani)))]
mod os_impl {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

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

    #[cfg(target_os = "linux")]
    fn atomic_write_file_uring(target: &Path, data: &[u8]) -> Result<(), io::Error> {
        let target_s = target.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
        })?;
        let c_target = path_to_cstring(target_s)?;
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };

        let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "temp file collision");
        for _ in 0..16 {
            let token = format_hex_128(random_128_bytes());
            let tmp_path = parent.join(format!(".finch-atomic-{token}.tmp"));
            let tmp_s = tmp_path.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
            })?;
            let c_tmp = path_to_cstring(tmp_s)?;
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
            match uring_fs::open_at(&c_tmp, flags, 0o600) {
                Ok(fd) => {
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
                    if let Err(e) = write_res {
                        let _ = uring_fs::unlink_at(&c_tmp, 0);
                        return Err(e);
                    }
                    if let Err(e) = uring_fs::rename_at(&c_tmp, &c_target) {
                        let _ = uring_fs::unlink_at(&c_tmp, 0);
                        return Err(e);
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err)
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
                    return Err(e);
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
        if (u32::from(stx.stx_mode) & libc::S_IFMT) != libc::S_IFDIR {
            return uring_fs::unlink_at(&c_path, 0);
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

    static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

    fn random_128_bytes() -> [u8; 16] {
        let mut buf = [0u8; 16];
        if let Ok(mut f) = File::open("/dev/urandom")
            && f.read_exact(&mut buf).is_ok()
        {
            return buf;
        }
        // Fallback deterministic-free mix if /dev/urandom is unavailable.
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

    fn map_io_err(e: &io::Error) -> (u8, String) {
        (fs_error_code(e.kind(), e.raw_os_error()), e.to_string())
    }

    fn path_to_utf8(p: &Path) -> Result<String, (u8, String)> {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| (FS_ERR_OTHER, "path is not valid UTF-8".to_owned()))
    }

    fn atomic_write_file(target: &Path, data: &[u8]) -> Result<(), io::Error> {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };

        let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "temp file collision");
        for _ in 0..16 {
            let token = format_hex_128(random_128_bytes());
            let tmp_name = format!(".finch-atomic-{token}.tmp");
            let tmp_path = parent.join(tmp_name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
            {
                Ok(mut f) => {
                    let write_res = f.write_all(data).and_then(|()| f.sync_all());
                    drop(f);
                    if let Err(e) = write_res {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e);
                    }
                    if let Err(e) = fs::rename(&tmp_path, target) {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e);
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err)
    }

    pub(super) fn exec_fs_op(
        op: i64,
        path_a: &str,
        path_b: &str,
        data: &[u8],
        flags: i64,
    ) -> Result<Vec<u8>, (u8, String)> {
        match op {
            FS_OP_READ_BYTES => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                #[cfg(target_os = "linux")]
                let bytes = if uring_fs::is_available() {
                    uring_fs::read_file_bytes(Path::new(path_a)).map_err(|e| map_io_err(&e))?
                } else {
                    fs::read(path_a).map_err(|e| map_io_err(&e))?
                };
                #[cfg(not(target_os = "linux"))]
                let bytes = fs::read(path_a).map_err(|e| map_io_err(&e))?;
                let mut out = Vec::with_capacity(bytes.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(&bytes);
                Ok(out)
            }
            FS_OP_WRITE_BYTES => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let target = Path::new(path_a);
                #[cfg(target_os = "linux")]
                if uring_fs::is_available() {
                    let res = match flags {
                        0 => uring_fs::write_file_bytes(
                            target,
                            data,
                            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                            0o666,
                        ),
                        1 => uring_fs::write_file_bytes(
                            target,
                            data,
                            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                            0o666,
                        ),
                        2 => atomic_write_file_uring(target, data),
                        3 => uring_fs::write_file_bytes(
                            target,
                            data,
                            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                            0o666,
                        ),
                        _ => {
                            return Err((
                                FS_ERR_INVALID_INPUT,
                                "invalid write_bytes flags".to_owned(),
                            ));
                        }
                    };
                    res.map_err(|e| map_io_err(&e))?;
                    return Ok(vec![1u8]);
                }
                let res = match flags {
                    0 => fs::write(target, data),
                    1 => OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(target)
                        .and_then(|mut f| f.write_all(data)),
                    2 => atomic_write_file(target, data),
                    3 => OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(target)
                        .and_then(|mut f| f.write_all(data)),
                    _ => {
                        return Err((FS_ERR_INVALID_INPUT, "invalid write_bytes flags".to_owned()));
                    }
                };
                res.map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_METADATA => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                #[cfg(target_os = "linux")]
                if uring_fs::is_available() {
                    let follow = match flags {
                        0 => true,
                        1 => false,
                        _ => {
                            return Err((
                                FS_ERR_INVALID_INPUT,
                                "invalid metadata flags".to_owned(),
                            ));
                        }
                    };
                    let c_path = path_to_cstring(path_a).map_err(|e| map_io_err(&e))?;
                    return match uring_fs::statx_path(&c_path, follow) {
                        Ok(stx) => {
                            let mode = u32::from(stx.stx_mode);
                            let kind = classify_statx_mode(mode);
                            Ok(encode_fs_metadata_present(
                                kind,
                                stx.stx_size,
                                mode,
                                stx.stx_mtime.tv_sec,
                                stx.stx_mtime.tv_nsec,
                            )
                            .to_vec())
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            Ok(encode_fs_metadata_absent().to_vec())
                        }
                        Err(e) => Err(map_io_err(&e)),
                    };
                }
                let meta_res = match flags {
                    0 => fs::metadata(path_a),
                    1 => fs::symlink_metadata(path_a),
                    _ => return Err((FS_ERR_INVALID_INPUT, "invalid metadata flags".to_owned())),
                };
                match meta_res {
                    Ok(meta) => {
                        let kind = classify_file_type(meta.file_type());
                        let size = meta.len();
                        let mode = meta.mode();
                        let mtime_sec = meta.mtime();
                        let mtime_nsec = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
                        Ok(
                            encode_fs_metadata_present(kind, size, mode, mtime_sec, mtime_nsec)
                                .to_vec(),
                        )
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        Ok(encode_fs_metadata_absent().to_vec())
                    }
                    Err(e) => Err(map_io_err(&e)),
                }
            }
            FS_OP_MKDIR => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                #[cfg(target_os = "linux")]
                if uring_fs::is_available() {
                    let res = match flags {
                        0 => path_to_cstring(path_a).and_then(|c| uring_fs::mkdir_at(&c, 0o777)),
                        1 => mkdir_all_uring(Path::new(path_a)),
                        _ => return Err((FS_ERR_INVALID_INPUT, "invalid mkdir flags".to_owned())),
                    };
                    res.map_err(|e| map_io_err(&e))?;
                    return Ok(vec![1u8]);
                }
                let res = match flags {
                    0 => fs::create_dir(path_a),
                    1 => fs::create_dir_all(path_a),
                    _ => return Err((FS_ERR_INVALID_INPUT, "invalid mkdir flags".to_owned())),
                };
                res.map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_REMOVE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                #[cfg(target_os = "linux")]
                if uring_fs::is_available() {
                    let res = match flags {
                        0 => path_to_cstring(path_a).and_then(|c| uring_fs::unlink_at(&c, 0)),
                        1 => path_to_cstring(path_a)
                            .and_then(|c| uring_fs::unlink_at(&c, libc::AT_REMOVEDIR)),
                        2 => remove_dir_all_uring(Path::new(path_a)),
                        _ => return Err((FS_ERR_INVALID_INPUT, "invalid remove flags".to_owned())),
                    };
                    res.map_err(|e| map_io_err(&e))?;
                    return Ok(vec![1u8]);
                }
                let res = match flags {
                    0 => fs::remove_file(path_a),
                    1 => fs::remove_dir(path_a),
                    2 => fs::remove_dir_all(path_a),
                    _ => return Err((FS_ERR_INVALID_INPUT, "invalid remove flags".to_owned())),
                };
                res.map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_RENAME => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                #[cfg(target_os = "linux")]
                if uring_fs::is_available() {
                    let c_old = path_to_cstring(path_a).map_err(|e| map_io_err(&e))?;
                    let c_new = path_to_cstring(path_b).map_err(|e| map_io_err(&e))?;
                    uring_fs::rename_at(&c_old, &c_new).map_err(|e| map_io_err(&e))?;
                    return Ok(vec![1u8]);
                }
                fs::rename(path_a, path_b).map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_COPY_FILE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let copied = fs::copy(path_a, path_b).map_err(|e| map_io_err(&e))?;
                let mut out = Vec::with_capacity(9);
                out.push(1u8);
                out.extend_from_slice(&copied.to_be_bytes());
                Ok(out)
            }
            FS_OP_SYMLINK => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                symlink(path_a, path_b).map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_READ_LINK => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let target = fs::read_link(path_a).map_err(|e| map_io_err(&e))?;
                let target_s = path_to_utf8(&target)?;
                let mut out = Vec::with_capacity(target_s.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(target_s.as_bytes());
                Ok(out)
            }
            FS_OP_CANONICALIZE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let canon = fs::canonicalize(path_a).map_err(|e| map_io_err(&e))?;
                let canon_s = path_to_utf8(&canon)?;
                let mut out = Vec::with_capacity(canon_s.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(canon_s.as_bytes());
                Ok(out)
            }
            FS_OP_LIST_DIR => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let rd = fs::read_dir(path_a).map_err(|e| map_io_err(&e))?;
                let mut entries: Vec<(u8, String)> = Vec::new();
                for item in rd {
                    let entry = item.map_err(|e| map_io_err(&e))?;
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
            FS_OP_SET_PERMISSIONS => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let mode = (flags as u32) & 0o7777;
                let perms = fs::Permissions::from_mode(mode);
                fs::set_permissions(path_a, perms).map_err(|e| map_io_err(&e))?;
                Ok(vec![1u8])
            }
            FS_OP_SYSTEM_TEMP_DIR => {
                let tmp = std::env::temp_dir();
                let s = path_to_utf8(&tmp)?;
                let mut out = Vec::with_capacity(s.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(s.as_bytes());
                Ok(out)
            }
            FS_OP_CREATE_TEMP => {
                validate_no_nul(path_a).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_temp_affix(path_b).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let suffix = core::str::from_utf8(data).map_err(|_| {
                    (
                        FS_ERR_INVALID_INPUT,
                        "temp suffix is not valid UTF-8".to_owned(),
                    )
                })?;
                validate_temp_affix(suffix).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;

                let base: PathBuf = if path_a.is_empty() {
                    std::env::temp_dir()
                } else {
                    let p = PathBuf::from(path_a);
                    if p.is_absolute() {
                        p
                    } else if let Ok(cwd) = std::env::current_dir() {
                        cwd.join(p)
                    } else {
                        p
                    }
                };

                let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "temp collision");
                for _ in 0..16 {
                    let token = format_hex_128(random_128_bytes());
                    let file_name = format!("{path_b}{token}{suffix}");
                    let candidate = base.join(file_name);
                    let create_res = match flags {
                        0 => OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&candidate)
                            .map(|_| ()),
                        1 => DirBuilder::new().mode(0o700).create(&candidate),
                        _ => {
                            return Err((
                                FS_ERR_INVALID_INPUT,
                                "invalid create_temp flags".to_owned(),
                            ));
                        }
                    };
                    match create_res {
                        Ok(()) => {
                            let created_s = path_to_utf8(&candidate)?;
                            let mut out = Vec::with_capacity(created_s.len().saturating_add(1));
                            out.push(1u8);
                            out.extend_from_slice(created_s.as_bytes());
                            return Ok(out);
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            last_err = e;
                        }
                        Err(e) => return Err(map_io_err(&e)),
                    }
                }
                Err(map_io_err(&last_err))
            }
            _ => Err((FS_ERR_INVALID_INPUT, "unknown fs operation".to_owned())),
        }
    }
}

#[cfg(any(miri, kani))]
mod os_impl {
    use super::*;

    pub(super) fn exec_fs_op(
        op: i64,
        path_a: &str,
        path_b: &str,
        data: &[u8],
        _flags: i64,
    ) -> Result<Vec<u8>, (u8, String)> {
        match op {
            FS_OP_READ_BYTES
            | FS_OP_WRITE_BYTES
            | FS_OP_METADATA
            | FS_OP_MKDIR
            | FS_OP_REMOVE
            | FS_OP_SET_PERMISSIONS
            | FS_OP_READ_LINK
            | FS_OP_CANONICALIZE
            | FS_OP_LIST_DIR => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
            }
            FS_OP_RENAME | FS_OP_SYMLINK | FS_OP_COPY_FILE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
            }
            FS_OP_SYSTEM_TEMP_DIR => {}
            FS_OP_CREATE_TEMP => {
                validate_no_nul(path_a).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_temp_affix(path_b).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let suffix = core::str::from_utf8(data).map_err(|_| {
                    (
                        FS_ERR_INVALID_INPUT,
                        "temp suffix is not valid UTF-8".to_owned(),
                    )
                })?;
                validate_temp_affix(suffix).map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
            }
            _ => return Err((FS_ERR_INVALID_INPUT, "unknown fs operation".to_owned())),
        }
        Err((
            FS_ERR_OTHER,
            "fs OS syscall unavailable under Miri/Kani".to_owned(),
        ))
    }
}

/// Unified C-ABI filesystem & tempfile runtime entry point.
///
/// Returns an RC=1 `[UInt8]` handle with `[1u8, ...payload...]` on success or
/// `[0u8, err_code_u8, ...utf8_err_msg...]` on failure.
///
/// # Safety
/// `path_a`, `path_b`, and `data` must each be null or a valid live Finch
/// `String` or `[UInt8]` `ObjHeader` handle.
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_fs_op_validation_and_metadata
pub unsafe extern "C" fn rt_batt_fs_op(
    op: i64,
    path_a: *const ObjHeader,
    path_b: *const ObjHeader,
    data: *const ObjHeader,
    flags: i64,
) -> *mut ObjHeader {
    if let Err(msg) = validate_fs_op_flags(op, flags) {
        return alloc_err_wire(FS_ERR_INVALID_INPUT, msg);
    }
    // SAFETY: Caller guarantees `path_a` is null or a valid Finch String/[UInt8] handle.
    // KANI: proof_batt_sys_fs_op_validation_and_metadata
    let path_a_s = match unsafe { read_string_handle(path_a) } {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    // SAFETY: Caller guarantees `path_b` is null or a valid Finch String/[UInt8] handle.
    // KANI: proof_batt_sys_fs_op_validation_and_metadata
    let path_b_s = match unsafe { read_string_handle(path_b) } {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    // SAFETY: Caller guarantees `data` is null or a valid Finch [UInt8]/String handle.
    // KANI: proof_batt_sys_fs_op_validation_and_metadata
    let data_bytes = unsafe { read_bytes_handle(data) };

    match os_impl::exec_fs_op(op, &path_a_s, &path_b_s, &data_bytes, flags) {
        Ok(wire) => alloc_u8_array_handle(&wire),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

/// Helper kept for internal uniformity with other modules.
#[allow(dead_code)]
pub(crate) fn alloc_fs_ok_empty() -> *mut ObjHeader {
    alloc_ok_wire(&[])
}
