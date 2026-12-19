//! This binary has a single test so no other test changes the process-wide
//! ARC telemetry between the two snapshots.

use finch_abi::ObjHeader;
use finch_rt::arc::header::{TelemetrySnapshot, rt_rc_dec};
use finch_rt::batteries::{rt_text_count_occurrences, rt_text_find, rt_text_previous_cluster};
use finch_rt::collections::string::{rt_string_byte_at, string_as_str, string_from_str};

#[test]
fn long_authority_search_allocates_no_finch_buffers() {
    let size = if cfg!(miri) { 24 } else { 131_072 };
    let authority = string_from_str(&"a".repeat(size)).cast::<ObjHeader>();
    let delimiter = string_from_str("/").cast::<ObjHeader>();
    let text = string_from_str("a/e\u{301}👩🏽‍💻").cast::<ObjHeader>();
    let before = TelemetrySnapshot::capture();
    // SAFETY: Each input is an immutable, live UTF-8 buffer through the
    // final read. Each independent owned result is released once.
    unsafe {
        for reverse in [0, 1] {
            assert_eq!(
                rt_text_find(authority, delimiter, 0, size as i64, reverse),
                -1
            );
        }
        assert_eq!(rt_text_count_occurrences(authority, delimiter), 0);
        for i in 0..size {
            assert!(!matches!(
                rt_string_byte_at(authority, i as i64),
                b'/' | b'?' | b'#'
            ));
        }
        assert_eq!(before.delta_allocs(), 0);

        let last = rt_text_previous_cluster(text, "a/e\u{301}👩🏽‍💻".len() as i64);
        assert_eq!(string_as_str(last.cast()), "👩🏽‍💻");
        let prev = rt_text_previous_cluster(text, "a/e\u{301}".len() as i64);
        assert_eq!(string_as_str(prev.cast()), "e\u{301}");
        rt_rc_dec(prev);
        rt_rc_dec(last);
        rt_rc_dec(text);
        rt_rc_dec(authority);
        rt_rc_dec(delimiter);
    }
}
