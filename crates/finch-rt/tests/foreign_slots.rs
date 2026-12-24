//! Isolate process-wide ARC counters from concurrent tests. File operations
//! use the native operating system. Miri checks the typed slot helpers.
#![cfg(not(miri))]
#![allow(clippy::unwrap_used)]

use core::ptr::null_mut;
use finch_rt::arc::{TelemetrySnapshot, rt_rc_dec};
use finch_rt::collections::string::{string_as_str, string_from_str};
use finch_rt::io::{
    rt_finch_file_close, rt_finch_file_open_read_only, rt_finch_file_read_all,
    rt_finch_file_read_line, rt_finch_file_reader, rt_finch_reader_read_bytes,
    rt_finch_reader_read_line,
};

const OK: i32 = -1;
const CLOSED: i32 = 0;
const OTHER: i32 = 3;

#[test]
fn omitted_buffers_still_consume_input_and_report_failures() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), b"skip\nabcsecond\nlast").unwrap();
    let start = TelemetrySnapshot::capture();
    let path = string_from_str(tmp.path().to_str().unwrap());
    let mut file = null_mut();
    let mut reader = null_mut();
    let mut line = null_mut();
    let mut err = null_mut();
    // SAFETY: Every input remains live through the call. Disjoint result
    // slots are either writable or omitted. Release every transferred claim.
    unsafe {
        assert_eq!(rt_finch_file_open_read_only(path, &mut file, &mut err), OK);
        assert_eq!(rt_finch_file_reader(file, &mut reader, &mut err), OK);
        let before = TelemetrySnapshot::capture();
        assert_eq!(rt_finch_file_read_line(file, null_mut(), &mut err), OK);
        assert_eq!(rt_finch_reader_read_line(reader, null_mut(), &mut err), OK);
        assert_eq!(
            rt_finch_reader_read_bytes(reader, 3, null_mut(), &mut err),
            OK
        );
        assert_eq!(rt_finch_file_read_all(file, null_mut(), &mut err), OK);
        assert!(err.is_null());
        let declined = before.delta_allocs();
        assert_eq!(rt_finch_file_read_line(file, &mut line, &mut err), OK);
        assert!(line.is_null());
        assert_eq!(rt_finch_reader_read_line(reader, &mut line, &mut err), OK);
        assert_eq!(string_as_str(line), "second");
        rt_rc_dec(line.cast());
        rt_rc_dec(reader);
        rt_finch_file_close(file);
        assert_eq!(rt_finch_file_read_all(file, null_mut(), &mut err), CLOSED);
        assert!(err.is_null());
        rt_rc_dec(file);
        std::fs::write(tmp.path(), [0xff, b'\n', 0xfe]).unwrap();
        assert_eq!(rt_finch_file_open_read_only(path, &mut file, &mut err), OK);
        assert_eq!(rt_finch_file_read_line(file, null_mut(), &mut err), OTHER);
        assert!(string_as_str(err).starts_with("the input is not valid"));
        rt_rc_dec(err.cast());
        assert_eq!(rt_finch_file_read_all(file, null_mut(), null_mut()), OTHER);
        rt_rc_dec(file);
        rt_rc_dec(path.cast());
        assert_eq!(
            (declined, start.delta_live()),
            (0, 0),
            "discarded reads must not allocate or leak Finch results"
        );
    }
}
