//! Native HTTP/HTTPS (TLS, HTTP/1.1, HTTP/2, HTTP/3) client runtime
//! (`rt_http_exchange`) linked directly against system `-lcurl`.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Input, buffer_export};
use finch_abi::ObjHeader;

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
use crate::batteries_sys::wire_sys::encode_http_response_wire;
use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, HTTP_VER_1_1, HTTP_VER_2, HTTP_VER_3, HTTP_VER_AUTO,
    HttpRequestSpec, alloc_err_wire, alloc_u8_array_handle, parse_http_request_wire,
    validate_http_method, validate_http_url,
};

/// libcurl `CURL_HTTP_VERSION_*` constants matching `<curl/curl.h>`.
pub(crate) const CURL_HTTP_VERSION_NONE: i64 = 0;
pub(crate) const CURL_HTTP_VERSION_1_0: i64 = 1;
pub(crate) const CURL_HTTP_VERSION_1_1: i64 = 2;
pub(crate) const CURL_HTTP_VERSION_2_0: i64 = 3;
pub(crate) const CURL_HTTP_VERSION_2TLS: i64 = 4;
pub(crate) const CURL_HTTP_VERSION_2_PRIOR_KNOWLEDGE: i64 = 5;
pub(crate) const CURL_HTTP_VERSION_3: i64 = 30;
pub(crate) const CURL_HTTP_VERSION_3ONLY: i64 = 31;

/// Pure mapper translating Finch `version_pref_u8` (`0=auto, 1=H1.1, 2=H2, 3=H3`)
/// into `CURLOPT_HTTP_VERSION` value.
pub(crate) const fn map_http_version_pref(version_pref: u8) -> i64 {
    match version_pref {
        HTTP_VER_1_1 => CURL_HTTP_VERSION_1_1,
        HTTP_VER_2 => CURL_HTTP_VERSION_2_0,
        HTTP_VER_3 => CURL_HTTP_VERSION_3,
        HTTP_VER_AUTO => CURL_HTTP_VERSION_NONE,
        _ => CURL_HTTP_VERSION_NONE,
    }
}

/// Pure mapper translating `CURLINFO_HTTP_VERSION` into Finch negotiated version code
/// (`1 = HTTP/1.x`, `2 = HTTP/2`, `3 = HTTP/3`).
pub(crate) const fn map_curl_negotiated_version(curl_ver: i64) -> u8 {
    match curl_ver {
        CURL_HTTP_VERSION_3 | CURL_HTTP_VERSION_3ONLY => HTTP_VER_3,
        CURL_HTTP_VERSION_2_0 | CURL_HTTP_VERSION_2TLS | CURL_HTTP_VERSION_2_PRIOR_KNOWLEDGE => {
            HTTP_VER_2
        }
        CURL_HTTP_VERSION_1_0 | CURL_HTTP_VERSION_1_1 => HTTP_VER_1_1,
        _ => HTTP_VER_1_1,
    }
}

/// Pure mapper clamping libcurl HTTP status code to `u16`.
pub(crate) const fn clamp_http_status(raw_code: i64) -> u16 {
    if raw_code <= 0 {
        0
    } else if raw_code > u16::MAX as i64 {
        u16::MAX
    } else {
        raw_code as u16
    }
}

/// Pure mapper converting a libcurl `CURLcode` into a non-zero wire error code byte.
pub(crate) const fn curl_rc_to_u8(rc: i32) -> u8 {
    let masked = (rc & 0xFF) as u8;
    if masked == 0 { 1 } else { masked }
}

/// Maximum response body size accepted in one exchange (64 MiB).
pub const MAX_RESP_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of response header pairs captured.
pub const MAX_RESP_HEADERS: usize = 4096;

/// Accumulates HTTP response body chunks delivered by libcurl's write callback.
#[derive(Debug, Default)]
pub struct BodyAccumulator {
    /// Buffered response bytes.
    pub bytes: Vec<u8>,
    /// An optional per-request cap, bounded by [`MAX_RESP_BODY_BYTES`].
    pub max_bytes: Option<usize>,
    /// Set when an incoming chunk would exceed either cap.
    pub overflowed: bool,
}

impl BodyAccumulator {
    fn limit(&self) -> usize {
        self.max_bytes
            .unwrap_or(MAX_RESP_BODY_BYTES)
            .min(MAX_RESP_BODY_BYTES)
    }
}

/// Accumulates HTTP response header pairs delivered by libcurl's header callback.
#[derive(Debug, Default)]
pub struct HeaderAccumulator {
    /// Parsed `(name, value)` header pairs for the final response (reset on redirects).
    pub headers: Vec<(String, String)>,
}

/// libcurl body write callback.
///
/// # Safety
/// If `size * nmemb > 0`, `ptr` must be valid for reads of `size * nmemb` bytes
/// (when non-null) and `userdata` must be null or point to a live, uniquely
/// accessible [`BodyAccumulator`].
// KANI: proof_batt_sys_http_wire_and_headers
pub unsafe extern "C" fn body_write_cb(
    ptr: *const u8,
    size: usize,
    nmemb: usize,
    userdata: *mut core::ffi::c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 {
        return 0;
    }
    if ptr.is_null() || userdata.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `userdata` is a valid `&mut BodyAccumulator`.
    // KANI: proof_batt_sys_http_wire_and_headers
    let acc = unsafe { &mut *userdata.cast::<BodyAccumulator>() };
    if acc.bytes.len().saturating_add(total) > acc.limit() {
        acc.overflowed = true;
        return 0;
    }
    // SAFETY: Caller guarantees `ptr` is readable for `total` bytes.
    // KANI: proof_batt_sys_http_wire_and_headers
    let chunk = unsafe { core::slice::from_raw_parts(ptr, total) };
    acc.bytes.extend_from_slice(chunk);
    total
}

/// libcurl response header callback.
///
/// # Safety
/// If `size * nmemb > 0`, `ptr` must be valid for reads of `size * nmemb` bytes
/// (when non-null) and `userdata` must be null or point to a live, uniquely
/// accessible [`HeaderAccumulator`].
// KANI: proof_batt_sys_http_wire_and_headers
pub unsafe extern "C" fn header_write_cb(
    ptr: *const u8,
    size: usize,
    nmemb: usize,
    userdata: *mut core::ffi::c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 {
        return 0;
    }
    if ptr.is_null() || userdata.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `ptr` is readable for `total` bytes.
    // KANI: proof_batt_sys_http_wire_and_headers
    let chunk = unsafe { core::slice::from_raw_parts(ptr, total) };
    // SAFETY: Caller guarantees `userdata` is a valid `&mut HeaderAccumulator`.
    // KANI: proof_batt_sys_http_wire_and_headers
    let acc = unsafe { &mut *userdata.cast::<HeaderAccumulator>() };
    if chunk.starts_with(b"HTTP/") {
        // New response status line (e.g. after following a redirect): reset headers.
        acc.headers.clear();
    } else if acc.headers.len() < MAX_RESP_HEADERS
        && let Some((k, v)) = crate::batteries_sys::wire_sys::parse_http_header_line(chunk)
    {
        acc.headers.push((k, v));
    }
    total
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
mod os_impl {
    use std::cell::RefCell;
    use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
    use std::sync::Once;

    use super::*;

    #[repr(C)]
    struct CurlEasy {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct CurlSlist {
        _private: [u8; 0],
    }

    const CURL_GLOBAL_DEFAULT: c_long = 3;
    const CURLE_OK: c_int = 0;

    // Verified against macOS SDK `<curl/curl.h>`.
    const CURLOPT_WRITEDATA: c_int = 10_001;
    const CURLOPT_URL: c_int = 10_002;
    const CURLOPT_WRITEFUNCTION: c_int = 20_011;
    const CURLOPT_POSTFIELDS: c_int = 10_015;
    const CURLOPT_HTTPHEADER: c_int = 10_023;
    const CURLOPT_HEADERDATA: c_int = 10_029;
    const CURLOPT_CUSTOMREQUEST: c_int = 10_036;
    const CURLOPT_NOBODY: c_int = 44;
    const CURLOPT_FOLLOWLOCATION: c_int = 52;
    const CURLOPT_HEADERFUNCTION: c_int = 20_079;
    const CURLOPT_HTTP_VERSION: c_int = 84;
    const CURLOPT_NOSIGNAL: c_int = 99;
    const CURLOPT_POSTFIELDSIZE_LARGE: c_int = 30_120;
    const CURLOPT_TIMEOUT_MS: c_int = 155;

    const CURLINFO_RESPONSE_CODE: c_int = 0x20_0002;
    const CURLINFO_HTTP_VERSION: c_int = 0x20_002E;

    // KANI: proof_batt_sys_http_wire_and_headers
    type CurlWriteFn = unsafe extern "C" fn(
        ptr: *const u8,
        size: usize,
        nmemb: usize,
        userdata: *mut c_void,
    ) -> usize;

    #[link(name = "curl")]
    // SAFETY: System libcurl C ABI declarations matching `<curl/curl.h>` (macOS/Linux LP64).
    // `curl_easy_setopt` and `curl_easy_getinfo` are declared variadic (`...`)
    // to match Darwin ARM64 and Linux AAPCS64/SysV varargs ABI.
    // KANI: proof_batt_sys_http_wire_and_headers
    unsafe extern "C" {
        fn curl_global_init(flags: c_long) -> c_int;
        fn curl_easy_init() -> *mut CurlEasy;
        fn curl_easy_reset(curl: *mut CurlEasy);
        fn curl_easy_cleanup(curl: *mut CurlEasy);
        fn curl_easy_setopt(curl: *mut CurlEasy, option: c_int, ...) -> c_int;
        fn curl_easy_perform(curl: *mut CurlEasy) -> c_int;
        fn curl_easy_getinfo(curl: *mut CurlEasy, info: c_int, ...) -> c_int;
        fn curl_easy_strerror(code: c_int) -> *const c_char;
        fn curl_slist_append(list: *mut CurlSlist, string: *const c_char) -> *mut CurlSlist;
        fn curl_slist_free_all(list: *mut CurlSlist);
    }

    fn ensure_curl_global_init() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            // SAFETY: `curl_global_init` is synchronized via `std::sync::Once`.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe {
                let _ = curl_global_init(CURL_GLOBAL_DEFAULT);
            }
        });
    }

    struct CurlEasyGuard(*mut CurlEasy);

    impl Drop for CurlEasyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `curl_easy_init`.
                // KANI: proof_batt_sys_http_wire_and_headers
                unsafe {
                    curl_easy_cleanup(self.0);
                }
                self.0 = core::ptr::null_mut();
            }
        }
    }

    thread_local! {
        static THREAD_CURL_HANDLE: RefCell<Option<CurlEasyGuard>> = const { RefCell::new(None) };
    }

    /// Borrows the current OS thread's pooled `CURL*` easy handle and resets it
    /// via `curl_easy_reset` before returning it to `THREAD_CURL_HANDLE` on drop
    /// so libcurl retains its DNS cache, TLS session cache, and live HTTP/1.1 /
    /// HTTP/2 connections without retaining any dangling stack pointers.
    struct PooledCurlHandle(Option<CurlEasyGuard>);

    impl PooledCurlHandle {
        fn acquire() -> Result<Self, (u8, String)> {
            let cached = THREAD_CURL_HANDLE
                .try_with(|slot| slot.borrow_mut().take())
                .ok()
                .flatten();
            let guard = match cached {
                Some(g) => g,
                None => {
                    // SAFETY: `curl_easy_init` allocates a new easy handle or returns null on OOM.
                    // KANI: proof_batt_sys_http_wire_and_headers
                    let raw = unsafe { curl_easy_init() };
                    if raw.is_null() {
                        return Err((FS_ERR_OTHER, "curl_easy_init failed".to_owned()));
                    }
                    CurlEasyGuard(raw)
                }
            };
            // SAFETY: `guard.0` is a live, non-null easy handle owned exclusively by this guard.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe {
                curl_easy_reset(guard.0);
            }
            Ok(Self(Some(guard)))
        }

        fn as_ptr(&self) -> *mut CurlEasy {
            self.0.as_ref().map_or(core::ptr::null_mut(), |g| g.0)
        }
    }

    impl Drop for PooledCurlHandle {
        fn drop(&mut self) {
            if let Some(guard) = self.0.take() {
                if !guard.0.is_null() {
                    // SAFETY: `guard.0` is a live easy handle; `curl_easy_reset` clears all
                    // request-scoped option pointers (`WRITEDATA`, `HEADERDATA`, `HTTPHEADER`,
                    // `POSTFIELDS`, etc.) while keeping the connection pool, DNS cache, and
                    // TLS session cache intact.
                    // KANI: proof_batt_sys_http_wire_and_headers
                    unsafe {
                        curl_easy_reset(guard.0);
                    }
                }
                let _ = THREAD_CURL_HANDLE.try_with(|slot| {
                    *slot.borrow_mut() = Some(guard);
                });
            }
        }
    }

    struct CurlSlistGuard(*mut CurlSlist);

    impl Drop for CurlSlistGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `curl_slist_append`.
                // KANI: proof_batt_sys_http_wire_and_headers
                unsafe {
                    curl_slist_free_all(self.0);
                }
                self.0 = core::ptr::null_mut();
            }
        }
    }

    fn curl_error_message(rc: c_int) -> String {
        // SAFETY: `curl_easy_strerror` returns a static NUL-terminated string.
        // KANI: proof_batt_sys_http_wire_and_headers
        let ptr = unsafe { curl_easy_strerror(rc) };
        if ptr.is_null() {
            format!("curl error {rc}")
        } else {
            // SAFETY: Static C string returned by libcurl.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    pub(super) fn perform_http_exchange(
        method: &str,
        url: &str,
        spec: &HttpRequestSpec,
    ) -> Result<Vec<u8>, (u8, String)> {
        ensure_curl_global_init();

        let c_url = CString::new(url)
            .map_err(|_| (FS_ERR_INVALID_INPUT, "HTTP URL contains NUL".to_owned()))?;
        let c_method = CString::new(method)
            .map_err(|_| (FS_ERR_INVALID_INPUT, "HTTP method contains NUL".to_owned()))?;

        // Build request header slist (kept alive across `curl_easy_perform`).
        let mut slist = CurlSlistGuard(core::ptr::null_mut());
        for (k, v) in &spec.headers {
            let line = if v.is_empty() {
                format!("{k};")
            } else {
                format!("{k}: {v}")
            };
            let c_line = CString::new(line).map_err(|_| {
                (
                    FS_ERR_INVALID_INPUT,
                    "HTTP header contains NUL byte".to_owned(),
                )
            })?;
            // SAFETY: `slist.0` is null or a valid slist; `c_line` is NUL-terminated.
            // KANI: proof_batt_sys_http_wire_and_headers
            let next = unsafe { curl_slist_append(slist.0, c_line.as_ptr()) };
            if next.is_null() {
                return Err((FS_ERR_OTHER, "curl_slist_append failed".to_owned()));
            }
            slist.0 = next;
        }

        let mut body_acc = BodyAccumulator {
            max_bytes: spec.max_response_bytes,
            ..BodyAccumulator::default()
        };
        let mut header_acc = HeaderAccumulator {
            headers: Vec::new(),
        };

        let write_fn: CurlWriteFn = body_write_cb;
        let header_fn: CurlWriteFn = header_write_cb;

        // Acquired after `c_url`, `c_method`, `slist`, `body_acc`, and `header_acc` so
        // `PooledCurlHandle::drop` calls `curl_easy_reset` before any pointed-to buffer drops.
        let pooled_curl = PooledCurlHandle::acquire()?;
        let curl_ptr = pooled_curl.as_ptr();

        // SAFETY: Every `curl_easy_setopt` call passes the exact C type expected by libcurl
        // for the corresponding `CURLOPT_*` constant; all pointed-to buffers outlive `perform`.
        // KANI: proof_batt_sys_http_wire_and_headers
        unsafe {
            let mut rc = curl_easy_setopt(curl_ptr, CURLOPT_URL, c_url.as_ptr());
            if rc == CURLE_OK {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_NOSIGNAL, 1 as c_long);
            }
            if rc == CURLE_OK {
                let follow: c_long = if spec.follow_redirects { 1 } else { 0 };
                rc = curl_easy_setopt(curl_ptr, CURLOPT_FOLLOWLOCATION, follow);
            }
            if rc == CURLE_OK && spec.timeout_ms > 0 {
                let timeout_l = c_long::try_from(spec.timeout_ms).unwrap_or(c_long::MAX);
                rc = curl_easy_setopt(curl_ptr, CURLOPT_TIMEOUT_MS, timeout_l);
            }
            if rc == CURLE_OK {
                let ver_l = map_http_version_pref(spec.version_pref) as c_long;
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HTTP_VERSION, ver_l);
            }
            if rc == CURLE_OK && !slist.0.is_null() {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HTTPHEADER, slist.0);
            }
            if rc == CURLE_OK {
                if method.eq_ignore_ascii_case("HEAD") {
                    rc = curl_easy_setopt(curl_ptr, CURLOPT_NOBODY, 1 as c_long);
                } else {
                    if !spec.body.is_empty() {
                        rc = curl_easy_setopt(
                            curl_ptr,
                            CURLOPT_POSTFIELDS,
                            spec.body.as_ptr().cast::<c_void>(),
                        );
                        if rc == CURLE_OK {
                            let body_len = i64::try_from(spec.body.len()).unwrap_or(i64::MAX);
                            rc = curl_easy_setopt(curl_ptr, CURLOPT_POSTFIELDSIZE_LARGE, body_len);
                        }
                    }
                    if rc == CURLE_OK && !method.eq_ignore_ascii_case("GET") {
                        rc = curl_easy_setopt(curl_ptr, CURLOPT_CUSTOMREQUEST, c_method.as_ptr());
                    }
                }
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_WRITEFUNCTION, write_fn);
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(
                    curl_ptr,
                    CURLOPT_WRITEDATA,
                    core::ptr::addr_of_mut!(body_acc).cast::<c_void>(),
                );
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HEADERFUNCTION, header_fn);
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(
                    curl_ptr,
                    CURLOPT_HEADERDATA,
                    core::ptr::addr_of_mut!(header_acc).cast::<c_void>(),
                );
            }
            if rc != CURLE_OK {
                return Err((curl_rc_to_u8(rc), curl_error_message(rc)));
            }

            let perf_rc = curl_easy_perform(curl_ptr);
            if perf_rc != CURLE_OK {
                if body_acc.overflowed {
                    return Err((
                        FS_ERR_OTHER,
                        format!("HTTP response body exceeded {} bytes", body_acc.limit()),
                    ));
                }
                return Err((curl_rc_to_u8(perf_rc), curl_error_message(perf_rc)));
            }

            let mut status_long: c_long = 0;
            let _ = curl_easy_getinfo(
                curl_ptr,
                CURLINFO_RESPONSE_CODE,
                core::ptr::addr_of_mut!(status_long),
            );
            let mut ver_long: c_long = CURL_HTTP_VERSION_1_1 as c_long;
            let _ = curl_easy_getinfo(
                curl_ptr,
                CURLINFO_HTTP_VERSION,
                core::ptr::addr_of_mut!(ver_long),
            );

            drop(pooled_curl);

            let status = clamp_http_status(status_long);
            let negotiated = map_curl_negotiated_version(ver_long);
            encode_http_response_wire(status, negotiated, &header_acc.headers, &body_acc.bytes)
                .map_err(|m| (FS_ERR_OTHER, m.to_owned()))
        }
    }
}

#[cfg(any(not(any(target_os = "macos", target_os = "linux")), miri, kani))]
mod os_impl {
    use super::*;

    pub(super) fn perform_http_exchange(
        _method: &str,
        _url: &str,
        _spec: &HttpRequestSpec,
    ) -> Result<Vec<u8>, (u8, String)> {
        Err((
            FS_ERR_OTHER,
            "http libcurl C FFI unavailable under Miri/Kani".to_owned(),
        ))
    }
}

buffer_export! {
    /// Performs an HTTP/HTTPS request exchange via libcurl.
    fn rt_http_exchange(
        method: input,
        url: input,
        req_wire: input,
    ) -> *mut ObjHeader => http_exchange;
}

fn http_exchange(method: Input<'_>, url: Input<'_>, req_wire: Input<'_>) -> *mut ObjHeader {
    let method_s = match method.owned_text() {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let valid_method = match validate_http_method(&method_s) {
        Ok(m) => m,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    let url_s = match url.owned_text() {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let valid_url = match validate_http_url(&url_s) {
        Ok(u) => u,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    let wire_bytes = req_wire.bytes().to_vec();
    let mut spec = match parse_http_request_wire(&wire_bytes) {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    let Some(limit) = crate::scope::deadline::limit_millis(
        spec.timeout_ms,
        crate::scope::deadline::remaining_millis(),
    ) else {
        return alloc_err_wire(FS_ERR_OTHER, "HTTP request deadline expired");
    };
    spec.timeout_ms = limit;
    let result = {
        let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
        os_impl::perform_http_exchange(valid_method, valid_url, &spec)
    };
    match result {
        Ok(wire) => alloc_u8_array_handle(&wire),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}
