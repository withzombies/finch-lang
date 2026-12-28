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

use crate::batteries::input::{Input, NewBytes, buffer_export};
use finch_abi::ObjHeader;

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
use crate::batteries_sys::wire_sys::encode_http_response_wire_handle;
use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, HTTP_VER_1_1, HTTP_VER_2, HTTP_VER_3, HTTP_VER_AUTO,
    HttpRequestSpec, alloc_err_wire, parse_http_request_wire, validate_http_method,
    validate_http_url,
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

/// The wire code that the standard library reads as `HttpError.timeout`.
#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
const CURLE_OPERATION_TIMEDOUT: u8 = 28;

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
    pub headers: Vec<(String, Vec<u8>)>,
    /// Why a header of the final response is not in `headers`.
    pub fault: Option<&'static str>,
}

/// The sockets that libcurl waits for, with `CURL_POLL_IN`, `CURL_POLL_OUT` or both.
#[derive(Debug, Default)]
pub struct SocketInterests(Vec<(i32, i32)>);

/// Both bits of `CURL_POLL_INOUT`. `CURL_POLL_NONE` and `CURL_POLL_REMOVE` have neither.
const CURL_POLL_INOUT: i32 = 3;

impl SocketInterests {
    /// Keep one entry for each socket, or none if libcurl has lost interest in it.
    pub fn set(&mut self, socket: i32, what: i32) {
        self.0.retain(|(known, _)| *known != socket);
        if what & CURL_POLL_INOUT != 0 {
            self.0.push((socket, what & CURL_POLL_INOUT));
        }
    }

    /// The sockets with their interests.
    pub fn as_slice(&self) -> &[(i32, i32)] {
        &self.0
    }
}

/// libcurl socket callback. It only records what libcurl waits for.
///
/// # Safety
/// `userdata` must be null or point to a live, uniquely accessible
/// [`SocketInterests`].
// KANI: proof_batt_sys_http_wire_and_headers
pub unsafe extern "C" fn socket_cb(
    _easy: *mut core::ffi::c_void,
    socket: i32,
    what: i32,
    userdata: *mut core::ffi::c_void,
    _socket_data: *mut core::ffi::c_void,
) -> i32 {
    if !userdata.is_null() {
        // SAFETY: Caller guarantees `userdata` is a valid `&mut SocketInterests`.
        // KANI: proof_batt_sys_http_wire_and_headers
        let interests = unsafe { &mut *userdata.cast::<SocketInterests>() };
        interests.set(socket, what);
    }
    0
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
        acc.fault = None;
        return total;
    }
    match crate::batteries_sys::wire_sys::parse_http_header_line(chunk) {
        Ok(None) => {}
        Ok(Some(_)) if acc.headers.len() >= MAX_RESP_HEADERS => {
            acc.fault = Some("too many response headers");
        }
        Ok(Some(header)) => acc.headers.push(header),
        Err(why) => acc.fault = Some(why),
    }
    total
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
mod os_impl {
    use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
    use std::sync::{Once, OnceLock};
    use std::time::{Duration, Instant};

    use crate::batteries_sys::http_idle::{IdlePool, origin_key};
    use crate::io::deadline::Deadline;
    use crate::sched::native::foreign;
    use crate::sched::poller::PollDirection;
    use crate::sched::worker::{current_task, yield_current_task};
    use crate::sync::semaphore::{NoPermit, PermitGuard, Semaphore};

    use super::*;

    #[repr(C)]
    struct CurlEasy {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct CurlMulti {
        _private: [u8; 0],
    }

    /// `CURLMsg`. The `data` union holds a pointer or the result of a transfer.
    #[repr(C)]
    struct CurlMsg {
        msg: c_int,
        easy: *mut CurlEasy,
        data: CurlMsgData,
    }

    #[repr(C)]
    union CurlMsgData {
        whatever: *mut c_void,
        result: c_int,
    }

    #[repr(C)]
    struct CurlSlist {
        _private: [u8; 0],
    }

    const CURL_GLOBAL_DEFAULT: c_long = 3;
    const CURLE_OK: c_int = 0;
    const CURLM_OK: c_int = 0;
    const CURLMSG_DONE: c_int = 1;
    const CURL_SOCKET_TIMEOUT: c_int = -1;
    const CURL_POLL_IN: c_int = 1;
    const CURL_POLL_OUT: c_int = 2;
    const CURLMOPT_SOCKETFUNCTION: c_int = 20_001;
    const CURLMOPT_SOCKETDATA: c_int = 10_002;
    const CURLMOPT_MAXCONNECTS: c_int = 6;

    /// Look at the transfer at least this often, like `curl_easy_perform`.
    const LONGEST_WAIT_MS: i64 = 1000;
    /// How long a session with an open connection waits for the next request.
    const KEEP_IDLE: Duration = Duration::from_secs(90);
    const MOST_IDLE: usize = 1024;
    /// How many descriptors the requests may use together, if the process may open
    /// that many. The libcurl of macOS uses `select` and can't connect with a
    /// descriptor above 1023. Linux has no such limit, but only about 28,000 local
    /// ports for one server, so 8192 requests with two connections each still fit.
    const MOST_FILES: usize = if cfg!(target_os = "macos") {
        1024
    } else {
        65_536
    };
    /// A session serves one origin and perhaps the target of a redirect.
    const OPEN_CONNECTIONS: c_long = 2;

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

    // KANI: proof_batt_sys_http_wire_and_headers
    type CurlSocketFn = unsafe extern "C" fn(
        easy: *mut c_void,
        socket: c_int,
        what: c_int,
        userdata: *mut c_void,
        socket_data: *mut c_void,
    ) -> c_int;

    #[link(name = "curl")]
    // SAFETY: System libcurl C ABI declarations matching `<curl/curl.h>` (macOS/Linux LP64).
    // `curl_easy_setopt`, `curl_multi_setopt` and `curl_easy_getinfo` are declared variadic (`...`)
    // to match Darwin ARM64 and Linux AAPCS64/SysV varargs ABI.
    // KANI: proof_batt_sys_http_wire_and_headers
    unsafe extern "C" {
        fn curl_global_init(flags: c_long) -> c_int;
        fn curl_easy_init() -> *mut CurlEasy;
        fn curl_easy_reset(curl: *mut CurlEasy);
        fn curl_easy_cleanup(curl: *mut CurlEasy);
        fn curl_easy_setopt(curl: *mut CurlEasy, option: c_int, ...) -> c_int;
        fn curl_easy_getinfo(curl: *mut CurlEasy, info: c_int, ...) -> c_int;
        fn curl_easy_strerror(code: c_int) -> *const c_char;
        fn curl_multi_init() -> *mut CurlMulti;
        fn curl_multi_cleanup(multi: *mut CurlMulti) -> c_int;
        fn curl_multi_setopt(multi: *mut CurlMulti, option: c_int, ...) -> c_int;
        fn curl_multi_add_handle(multi: *mut CurlMulti, easy: *mut CurlEasy) -> c_int;
        fn curl_multi_remove_handle(multi: *mut CurlMulti, easy: *mut CurlEasy) -> c_int;
        fn curl_multi_socket_action(
            multi: *mut CurlMulti,
            socket: c_int,
            events: c_int,
            running: *mut c_int,
        ) -> c_int;
        fn curl_multi_timeout(multi: *mut CurlMulti, milliseconds: *mut c_long) -> c_int;
        fn curl_multi_info_read(multi: *mut CurlMulti, queued: *mut c_int) -> *mut CurlMsg;
        fn curl_multi_strerror(code: c_int) -> *const c_char;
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

    /// One easy handle and the multi handle that runs it and keeps its connections.
    /// The task owns the session during a request, so it can wait without a thread.
    struct CurlSession {
        easy: *mut CurlEasy,
        multi: *mut CurlMulti,
        /// From `Box::into_raw`. Curl writes to it during calls with `multi`.
        sockets: *mut SocketInterests,
    }

    // SAFETY: Curl lets any thread use its handles if only one does at a time. A
    // session has one owner: a request, or the pool of idle sessions under its lock.
    // KANI: proof_batt_sys_http_wire_and_headers
    unsafe impl Send for CurlSession {}

    impl CurlSession {
        fn new() -> Result<Self, (u8, String)> {
            // SAFETY: Both functions allocate a new handle or return null on OOM.
            // KANI: proof_batt_sys_http_wire_and_headers
            let (easy, multi) = unsafe { (curl_easy_init(), curl_multi_init()) };
            let sockets = Box::into_raw(Box::default());
            // Dropping a half-made session frees the parts that exist.
            let session = Self {
                easy,
                multi,
                sockets,
            };
            if easy.is_null() || multi.is_null() {
                return Err((FS_ERR_OTHER, "curl_easy_init failed".to_owned()));
            }
            let callback: CurlSocketFn = socket_cb;
            // SAFETY: `multi` is live. Each option gets the C type that curl expects, and
            // `sockets` lives until after `curl_multi_cleanup`.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe {
                check_multi(curl_multi_setopt(multi, CURLMOPT_SOCKETFUNCTION, callback))?;
                check_multi(curl_multi_setopt(
                    multi,
                    CURLMOPT_SOCKETDATA,
                    sockets.cast::<c_void>(),
                ))?;
                check_multi(curl_multi_setopt(
                    multi,
                    CURLMOPT_MAXCONNECTS,
                    OPEN_CONNECTIONS,
                ))?;
            }
            Ok(session)
        }

        /// Let curl use the sockets that are ready and handle its timers. Returns
        /// the result of the transfer once it has ended.
        fn advance(&self) -> Result<Option<c_int>, (u8, String)> {
            let mut running: c_int = 0;
            let sockets = self.sockets().into_iter().map(|(socket, _)| socket);
            for socket in sockets.chain([CURL_SOCKET_TIMEOUT]) {
                // SAFETY: The multi handle is live and this task alone uses it. With no
                // event bits, curl tests the socket itself and ignores one it has closed.
                // The request keeps every buffer that the easy handle points to alive.
                // KANI: proof_batt_sys_http_wire_and_headers
                check_multi(unsafe {
                    curl_multi_socket_action(self.multi, socket, 0, &mut running)
                })?;
            }
            if running > 0 {
                Ok(None)
            } else {
                self.outcome().map(Some)
            }
        }

        fn outcome(&self) -> Result<c_int, (u8, String)> {
            loop {
                let mut queued: c_int = 0;
                // SAFETY: The multi handle is live. A message stays valid until the next
                // call with this handle.
                // KANI: proof_batt_sys_http_wire_and_headers
                let message = unsafe { curl_multi_info_read(self.multi, &mut queued).as_ref() };
                let Some(message) = message else {
                    return Err((FS_ERR_OTHER, "curl ended without a result".to_owned()));
                };
                if message.msg == CURLMSG_DONE && message.easy == self.easy {
                    // SAFETY: Curl sets `result` in the union for `CURLMSG_DONE`.
                    // KANI: proof_batt_sys_http_wire_and_headers
                    return Ok(unsafe { message.data.result });
                }
            }
        }

        fn sockets(&self) -> Vec<(c_int, c_int)> {
            // SAFETY: The box is live, and curl touches it only during a call with
            // `multi`. No such call is running.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe { &*self.sockets }.as_slice().to_vec()
        }

        /// How long curl can wait without an event on one of its sockets.
        fn patience_ms(&self) -> Result<i64, (u8, String)> {
            let mut milliseconds: c_long = -1;
            // SAFETY: The multi handle is live and the output is writable.
            // KANI: proof_batt_sys_http_wire_and_headers
            check_multi(unsafe { curl_multi_timeout(self.multi, &mut milliseconds) })?;
            Ok(if milliseconds < 0 {
                LONGEST_WAIT_MS
            } else {
                milliseconds.min(LONGEST_WAIT_MS)
            })
        }
    }

    impl Drop for CurlSession {
        fn drop(&mut self) {
            // SAFETY: Curl allocated the handles that are not null. `Lease` has
            // detached the easy handle. `sockets` came from `Box::into_raw`, and
            // nothing can call back after the multi handle is gone.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe {
                if !self.easy.is_null() {
                    curl_easy_cleanup(self.easy);
                }
                if !self.multi.is_null() {
                    curl_multi_cleanup(self.multi);
                }
                drop(Box::from_raw(self.sockets));
            }
        }
    }

    fn check_multi(code: c_int) -> Result<(), (u8, String)> {
        if code == CURLM_OK {
            return Ok(());
        }
        // SAFETY: `curl_multi_strerror` returns a static NUL-terminated string.
        // KANI: proof_batt_sys_http_wire_and_headers
        let text = unsafe { CStr::from_ptr(curl_multi_strerror(code)) };
        Err((FS_ERR_OTHER, text.to_string_lossy().into_owned()))
    }

    /// Idle sessions of all threads.
    fn idle() -> &'static IdlePool<CurlSession> {
        static IDLE: OnceLock<IdlePool<CurlSession>> = OnceLock::new();
        IDLE.get_or_init(|| IdlePool::new(session_limit().min(MOST_IDLE), KEEP_IDLE))
    }

    /// How many requests run at once, and how many idle sessions stay: with up to
    /// four descriptors each, together no more than the process may open
    /// and curl can use.
    fn session_limit() -> usize {
        let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        let files = files.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
        (files.min(MOST_FILES) / 8).max(8)
    }

    /// A request beyond the limit waits for its turn here and does not fail for lack
    /// of descriptors. Returns what is left of its own time limit.
    fn permit(timeout_ms: i64) -> Result<(PermitGuard<'static>, i64), (u8, String)> {
        static RUNNING: OnceLock<Semaphore> = OnceLock::new();
        let running = RUNNING.get_or_init(|| Semaphore::new(session_limit()));
        let start = Instant::now();
        let limit = u64::try_from(timeout_ms).unwrap_or(0);
        // The network or a time limit ends the running requests, so this wait is
        // never part of a deadlock.
        let _external_wake = crate::sync::actor::waits::interruptible();
        let permit = if limit == 0 {
            running.acquire().map_err(NoPermit::Interrupted)
        } else {
            running.acquire_within(limit)
        };
        let waited = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        match permit {
            Ok(permit) if limit == 0 => Ok((permit, timeout_ms)),
            Ok(permit) if waited < timeout_ms => Ok((permit, timeout_ms - waited)),
            Ok(_) | Err(NoPermit::TooLate) => Err(timed_out()),
            Err(NoPermit::Interrupted(_)) => Err(interrupted().err().unwrap_or_else(cancelled)),
        }
    }

    /// A session taken from the idle ones for one request. After a complete reply it
    /// goes back with its DNS cache, TLS sessions and live connections and without a
    /// pointer into the request.
    struct Lease {
        session: Option<CurlSession>,
        origin: String,
        reusable: bool,
    }

    impl Lease {
        fn acquire(url: &str, version: u8) -> Result<(Self, *mut CurlEasy), (u8, String)> {
            let origin = origin_key(url, version);
            let session = idle().take(&origin, CurlSession::new)?;
            let easy = session.easy;
            let lease = Self {
                session: Some(session),
                origin,
                reusable: false,
            };
            Ok((lease, easy))
        }
    }

    impl Drop for Lease {
        fn drop(&mut self) {
            if let Some(session) = self.session.take() {
                // SAFETY: Both handles are live. Curl closes the connection of an
                // unfinished transfer and accepts an easy handle that was never
                // attached. `curl_easy_reset` clears all request-scoped option pointers
                // (`WRITEDATA`, `HEADERDATA`, `HTTPHEADER`, `POSTFIELDS`, etc.).
                // KANI: proof_batt_sys_http_wire_and_headers
                unsafe {
                    curl_multi_remove_handle(session.multi, session.easy);
                    curl_easy_reset(session.easy);
                }
                if self.reusable {
                    idle().give_back(std::mem::take(&mut self.origin), session);
                }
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

    /// A prepared request. The lease comes first, so its drop makes curl forget the
    /// header list before that is freed.
    struct Exchange {
        lease: Lease,
        _headers: CurlSlistGuard,
    }

    impl Exchange {
        fn session(&self) -> Result<&CurlSession, (u8, String)> {
            let session = self.lease.session.as_ref();
            session.ok_or_else(|| (FS_ERR_OTHER, "the curl session is gone".to_owned()))
        }

        /// Run the transfer to its curl result. Curl runs on the native stack in
        /// short steps. Between them the task waits without a thread, so it notices
        /// a cancellation at once and does not delay other tasks.
        fn run(&self) -> Result<c_int, (u8, String)> {
            let session = self.session()?;
            loop {
                interrupted()?;
                if let Some(result) = foreign(|| session.advance())? {
                    return Ok(result);
                }
                let patience = foreign(|| session.patience_ms())?;
                if patience > 0 {
                    wait(&session.sockets(), patience)?;
                } else if current_task().is_some_and(|task| task.is_yield_requested()) {
                    yield_current_task();
                }
            }
        }

        fn status(&self) -> Result<(u16, u8), (u8, String)> {
            let easy = self.session()?.easy;
            let mut status: c_long = 0;
            let mut version: c_long = CURL_HTTP_VERSION_1_1 as c_long;
            // SAFETY: The easy handle is live and both outputs are writable `long`s.
            // KANI: proof_batt_sys_http_wire_and_headers
            unsafe {
                let _ = curl_easy_getinfo(easy, CURLINFO_RESPONSE_CODE, &raw mut status);
                let _ = curl_easy_getinfo(easy, CURLINFO_HTTP_VERSION, &raw mut version);
            }
            Ok((
                clamp_http_status(status),
                map_curl_negotiated_version(version),
            ))
        }
    }

    fn wait(sockets: &[(c_int, c_int)], milliseconds: i64) -> Result<(), (u8, String)> {
        let mut interests = Vec::with_capacity(sockets.len() * 2);
        for &(socket, what) in sockets {
            if what & CURL_POLL_IN != 0 {
                interests.push((socket, PollDirection::Read));
            }
            if what & CURL_POLL_OUT != 0 {
                interests.push((socket, PollDirection::Write));
            }
        }
        let waited = Deadline::new(milliseconds).and_then(|until| until.wait(&interests));
        interrupted()?;
        waited.map_err(|_| {
            (
                FS_ERR_OTHER,
                "could not wait for the HTTP connection".to_owned(),
            )
        })
    }

    pub(super) fn perform_http_exchange(
        method: &str,
        url: &str,
        spec: &HttpRequestSpec<'_>,
    ) -> Result<*mut ObjHeader, (u8, String)> {
        // Released after the session is idle again, so the next request can take it.
        let (_permit, timeout_ms) = permit(spec.timeout_ms)?;
        // Curl writes here through pointers until the exchange is dropped. The
        // frame of a waiting task keeps its address.
        let mut body = BodyAccumulator {
            max_bytes: spec.max_response_bytes,
            ..BodyAccumulator::default()
        };
        let mut headers = HeaderAccumulator::default();
        let (body_ptr, headers_ptr) = (&raw mut body, &raw mut headers);
        let mut exchange =
            foreign(|| prepare(method, url, spec, timeout_ms, body_ptr, headers_ptr))?;
        let ended = exchange.run();
        let (ended, status) = foreign(move || {
            let status = exchange.status();
            exchange.lease.reusable = matches!(ended, Ok(CURLE_OK));
            drop(exchange);
            (ended, status)
        });
        match ended? {
            CURLE_OK => {
                let (status, version) = status?;
                if let Some(why) = headers.fault {
                    return Err((FS_ERR_OTHER, why.to_owned()));
                }
                foreign(|| {
                    encode_http_response_wire_handle(status, version, &headers.headers, &body.bytes)
                })
                .map_err(|m| (FS_ERR_OTHER, m.to_owned()))
            }
            _ if body.overflowed => Err((
                FS_ERR_OTHER,
                format!("HTTP response body exceeded {} bytes", body.limit()),
            )),
            code => Err((curl_rc_to_u8(code), curl_error_message(code))),
        }
    }

    fn prepare(
        method: &str,
        url: &str,
        spec: &HttpRequestSpec<'_>,
        timeout_ms: i64,
        body: *mut BodyAccumulator,
        headers: *mut HeaderAccumulator,
    ) -> Result<Exchange, (u8, String)> {
        ensure_curl_global_init();

        let c_url = CString::new(url)
            .map_err(|_| (FS_ERR_INVALID_INPUT, "HTTP URL contains NUL".to_owned()))?;
        let c_method = CString::new(method)
            .map_err(|_| (FS_ERR_INVALID_INPUT, "HTTP method contains NUL".to_owned()))?;

        // Build request header slist (kept alive by the exchange).
        let mut slist = CurlSlistGuard(core::ptr::null_mut());
        for (k, v) in &spec.headers {
            let line = match v.is_empty() {
                true => [k.as_bytes(), b";"].concat(),
                false => [k.as_bytes(), b": ", v].concat(),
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

        let write_fn: CurlWriteFn = body_write_cb;
        let header_fn: CurlWriteFn = header_write_cb;

        let (lease, curl_ptr) = Lease::acquire(url, spec.version_pref)?;
        let header_list = slist.0;
        let exchange = Exchange {
            lease,
            _headers: slist,
        };

        // SAFETY: Every `curl_easy_setopt` call passes the exact C type expected by libcurl
        // for the corresponding `CURLOPT_*` constant. Curl copies the strings. The caller keeps
        // the request body and both accumulators alive until it has dropped the exchange.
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
            if rc == CURLE_OK && timeout_ms > 0 {
                let timeout_l = c_long::try_from(timeout_ms).unwrap_or(c_long::MAX);
                rc = curl_easy_setopt(curl_ptr, CURLOPT_TIMEOUT_MS, timeout_l);
            }
            if rc == CURLE_OK {
                let ver_l = map_http_version_pref(spec.version_pref) as c_long;
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HTTP_VERSION, ver_l);
            }
            if rc == CURLE_OK && !header_list.is_null() {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HTTPHEADER, header_list);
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
                rc = curl_easy_setopt(curl_ptr, CURLOPT_WRITEDATA, body.cast::<c_void>());
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HEADERFUNCTION, header_fn);
            }
            if rc == CURLE_OK {
                rc = curl_easy_setopt(curl_ptr, CURLOPT_HEADERDATA, headers.cast::<c_void>());
            }
            if rc != CURLE_OK {
                return Err((curl_rc_to_u8(rc), curl_error_message(rc)));
            }

            let session = exchange.session()?;
            check_multi(curl_multi_add_handle(session.multi, session.easy))?;
        }
        Ok(exchange)
    }
}

#[cfg(any(not(any(target_os = "macos", target_os = "linux")), miri, kani))]
mod os_impl {
    use super::*;

    pub(super) fn perform_http_exchange(
        _method: &str,
        _url: &str,
        _spec: &HttpRequestSpec<'_>,
    ) -> Result<*mut ObjHeader, (u8, String)> {
        Err((
            FS_ERR_OTHER,
            "http libcurl C FFI unavailable under Miri/Kani".to_owned(),
        ))
    }
}

buffer_export! {
    /// Performs an HTTP/HTTPS request exchange via libcurl.
    #[builtin("http", Wait)]
    fn rt_http_exchange(
        method: raw_text,
        url: raw_text,
        req_wire: raw_bytes,
    ) -> NewBytes => http_exchange;
}

/// The deadline can pass here just before curl reports it, and gives the same error.
#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
fn interrupted() -> Result<(), (u8, String)> {
    if crate::io::deadline::check_cancellation().is_ok() {
        return Ok(());
    }
    if crate::scope::deadline::expired() {
        return Err(timed_out());
    }
    Err(cancelled())
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
fn timed_out() -> (u8, String) {
    (
        CURLE_OPERATION_TIMEDOUT,
        "HTTP request timed out".to_owned(),
    )
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
fn cancelled() -> (u8, String) {
    (FS_ERR_OTHER, "HTTP request cancelled".to_owned())
}

fn http_exchange(method: Input<'_>, url: Input<'_>, req_wire: Input<'_>) -> *mut ObjHeader {
    let valid_method = match method.checked_text().and_then(validate_http_method) {
        Ok(m) => m,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    let valid_url = match url.checked_text().and_then(validate_http_url) {
        Ok(u) => u,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    // The caller keeps its arguments until this call returns, also while the task
    // waits. Curl has forgotten CURLOPT_POSTFIELDS by then.
    let mut spec = match parse_http_request_wire(req_wire.bytes()) {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };

    // Cleanup code, where cancellation is masked, has no deadline around it.
    let Some(limit) = crate::scope::deadline::limit_millis(
        spec.timeout_ms,
        crate::io::deadline::remaining_millis(),
    ) else {
        return alloc_err_wire(FS_ERR_OTHER, "HTTP request deadline expired");
    };
    spec.timeout_ms = limit;
    match os_impl::perform_http_exchange(valid_method, valid_url, &spec) {
        Ok(handle) => handle,
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}
