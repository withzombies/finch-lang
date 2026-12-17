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
        flags: i64,
    ) -> Result<Vec<u8>, (u8, String)> {
        match op {
            FS_OP_READ_BYTES => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                Ok(vec![1u8, b'm', b'o', b'c', b'k'])
            }
            FS_OP_WRITE_BYTES => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let _ = (data, flags);
                Ok(vec![1u8])
            }
            FS_OP_METADATA => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                if path_a.ends_with("missing") {
                    Ok(encode_fs_metadata_absent().to_vec())
                } else {
                    Ok(
                        encode_fs_metadata_present(FS_KIND_FILE, 4, 0o100644, 1_700_000_000, 0)
                            .to_vec(),
                    )
                }
            }
            FS_OP_MKDIR | FS_OP_REMOVE | FS_OP_SET_PERMISSIONS => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                Ok(vec![1u8])
            }
            FS_OP_RENAME | FS_OP_SYMLINK => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                Ok(vec![1u8])
            }
            FS_OP_COPY_FILE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                validate_non_empty_path(path_b)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let mut out = Vec::with_capacity(9);
                out.push(1u8);
                out.extend_from_slice(&4u64.to_be_bytes());
                Ok(out)
            }
            FS_OP_READ_LINK | FS_OP_CANONICALIZE => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let mut out = Vec::with_capacity(path_a.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(path_a.as_bytes());
                Ok(out)
            }
            FS_OP_LIST_DIR => {
                validate_non_empty_path(path_a)
                    .map_err(|m| (FS_ERR_INVALID_INPUT, m.to_owned()))?;
                let entries = vec![(FS_KIND_FILE, "a.txt".to_owned())];
                encode_fs_list_dir(&entries).map_err(|m| (FS_ERR_OTHER, m.to_owned()))
            }
            FS_OP_SYSTEM_TEMP_DIR => Ok(b"\x01/tmp".to_vec()),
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
                let token = format_hex_128([0xAB; 16]);
                let base = if path_a.is_empty() { "/tmp" } else { path_a };
                let path = format!("{base}/{path_b}{token}{suffix}");
                let mut out = Vec::with_capacity(path.len().saturating_add(1));
                out.push(1u8);
                out.extend_from_slice(path.as_bytes());
                Ok(out)
            }
            _ => Err((FS_ERR_INVALID_INPUT, "unknown fs operation".to_owned())),
        }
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
