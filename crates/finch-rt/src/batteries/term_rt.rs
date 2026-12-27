//! Terminal capabilities, literal text and extended grapheme measurements.
//! Underlying text and SGR rendering stay in the Finch term module.

use std::fmt::Write as _;
use std::io::{self, IsTerminal};

use finch_abi::ObjHeader;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::input::{Flag, NewBytes, NewText, buffer_export};
use super::wire::alloc_u8_array;
use crate::collections::string::string_from_str;

type Text<'a> = Result<&'a str, core::str::Utf8Error>;
type Handle = *mut ObjHeader;

fn depth(terminal: bool, term: &str, color_term: &str, no_color: bool) -> i64 {
    if !terminal || no_color || term.eq_ignore_ascii_case("dumb") {
        return 0;
    }
    if color_term.eq_ignore_ascii_case("truecolor")
        || color_term.eq_ignore_ascii_case("24bit")
        || term.ends_with("-direct")
    {
        3
    } else if term.contains("256color") {
        2
    } else {
        1
    }
}

fn detect(stderr: u8) -> i64 {
    let terminal = if stderr != 0 {
        io::stderr().is_terminal()
    } else {
        io::stdout().is_terminal()
    };
    depth(
        terminal,
        &std::env::var("TERM").unwrap_or_default(),
        &std::env::var("COLORTERM").unwrap_or_default(),
        std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
    )
}

/// Prepare a complete record before taking the stream lock. Each handle
/// shares its lock with ordinary writers to the same Rust standard stream.
fn write_record(text: Text<'_>, stderr: u8) -> u8 {
    let Ok(text) = text else { return 0 };
    let mut bytes = Vec::with_capacity(text.len() + 1);
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(b'\n');
    fn send(mut sink: impl io::Write, bytes: &[u8]) -> io::Result<()> {
        // Another writer may have held the stream lock past this deadline.
        if crate::sched::worker::cancellation_pending() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        sink.write_all(bytes)?;
        sink.flush()
    }
    // Acquiring the stream lock and writing to a full pipe can both block.
    let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
    let sent = if stderr != 0 {
        send(io::stderr().lock(), &bytes)
    } else {
        send(io::stdout().lock(), &bytes)
    };
    u8::from(sent.is_ok())
}

/// Signal an unchanged literal with the empty handle. The caller then keeps
/// its original String, avoiding a second allocation for printable spans.
fn escape_literal(text: Text<'_>) -> Handle {
    let Ok(text) = text else {
        return core::ptr::null_mut();
    };
    if !text.chars().any(char::is_control) {
        return core::ptr::null_mut();
    }
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\r' => output.push_str("\\r"),
            '\n' => output.push_str("\\n"),
            '\t' => output.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(output, "\\x{:02X}", c as u32);
            }
            _ => output.push(c),
        }
    }
    string_from_str(&output).cast()
}

/// A byte mask keeps style-boundary adjustment linear even when many source
/// spans contribute to a single cluster. The end of the text is implicit.
fn boundaries(text: Text<'_>) -> Handle {
    let text = text.unwrap_or_default();
    let mut starts = vec![0; text.len()];
    for (offset, _) in text.grapheme_indices(true) {
        starts[offset] = 1;
    }
    alloc_u8_array(&starts)
}

fn width(cluster: &str, wide: bool) -> usize {
    if wide {
        cluster.width_cjk()
    } else {
        cluster.width()
    }
}

fn columns(text: Text<'_>, wide: u8) -> i64 {
    text.unwrap_or_default()
        .graphemes(true)
        .map(|g| width(g, wide != 0))
        .sum::<usize>() as i64
}

/// Byte position immediately after the longest whole-cluster prefix that fits.
fn prefix(text: Text<'_>, cells: i64, wide: u8) -> i64 {
    let mut remaining = cells.max(0) as usize;
    let mut bytes = 0;
    for cluster in text.unwrap_or_default().graphemes(true) {
        let Some(next) = remaining.checked_sub(width(cluster, wide != 0)) else {
            break;
        };
        remaining = next;
        bytes += cluster.len();
    }
    bytes as i64
}

// xterm's default 16 basic colors, 6x6x6 cube and 24 grayscale stops.
pub(crate) fn palette(index: u8) -> [u8; 3] {
    const BASIC: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    const STOPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match index {
        0..=15 => BASIC[index as usize],
        16..=231 => {
            let n = usize::from(index - 16);
            [STOPS[n / 36], STOPS[n / 6 % 6], STOPS[n % 6]]
        }
        _ => [8 + (index - 232) * 10; 3],
    }
}

/// Minimum squared RGB distance, with ties resolved by the lowest index.
/// Use the standardized cube and grayscale entries for indexed output.
fn nearest(red: i64, green: i64, blue: i64, indexed: u8) -> i64 {
    let target = [red, green, blue].map(|v| v.clamp(0, 255) as i32);
    let range = if indexed != 0 { 16..=255 } else { 0..=15 };
    let winner = range.min_by_key(|&index| {
        let rgb = palette(index);
        rgb.iter()
            .zip(target)
            .map(|(&value, wanted)| (i32::from(value) - wanted).pow(2))
            .sum::<i32>()
    });
    i64::from(winner.unwrap_or_default())
}

fn basic(index: i64) -> i64 {
    let [r, g, b] = palette(index.clamp(0, 255) as u8);
    nearest(r.into(), g.into(), b.into(), 0)
}

buffer_export! {
    #[builtin("term", Blocking)]
    fn rt_term_detect(stderr: flag) -> i64 => detect;
}
buffer_export! {
    #[builtin("http", "term", Blocking)]
    fn rt_term_write(text: text, stderr: flag) -> Flag => write_record;
}
buffer_export! {
    #[builtin("term", "strings", Allocate)]
    fn rt_term_escape(text: text) -> NewText => escape_literal;
}
buffer_export! {
    #[builtin("term", Allocate)]
    fn rt_term_boundaries(text: text) -> NewBytes => boundaries;
}
buffer_export! {
    #[builtin("term", Allocate)]
    fn rt_term_columns(text: text, wide: flag) -> i64 => columns;
}
buffer_export! {
    #[builtin("term", Allocate)]
    fn rt_term_prefix(text: text, cells: i64, wide: flag) -> i64 => prefix;
}
buffer_export! {
    #[builtin("term", Pure)]
    fn rt_term_nearest(r: i64, g: i64, b: i64, indexed: flag) -> i64 => nearest;
}
buffer_export! {
    #[builtin("term", Pure)]
    fn rt_term_basic(index: i64) -> i64 => basic;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_dec;
    use crate::collections::string::string_as_str;

    #[test]
    fn terminal_policy_obeys_the_selected_stream() {
        assert_eq!(depth(false, "xterm-256color", "truecolor", false), 0);
        assert_eq!(depth(true, "xterm-256color", "truecolor", true), 0);
        assert_eq!(depth(true, "dumb", "truecolor", false), 0);
        assert_eq!(depth(true, "xterm-256color", "24bit", false), 3);
        assert_eq!(depth(true, "xterm-256color", "", false), 2);
        assert_eq!(depth(true, "vt100", "", false), 1);
    }

    #[test]
    fn miri_term_sanitizes_each_control_and_preserves_graphemes() {
        let (major, minor, patch) = unicode_width::UNICODE_VERSION;
        assert_eq!(
            unicode_segmentation::UNICODE_VERSION,
            (major.into(), minor.into(), patch.into())
        );
        let controls = "x\x1b[0m\r\n\t\0\u{7f}\u{80}\u{9f}";
        let line = "e\u{301}👩🏽‍💻鳥";
        let raw = string_from_str(controls).cast::<ObjHeader>();
        let text = string_from_str(line).cast::<ObjHeader>();
        // SAFETY: Both input buffers remain live and immutable through their
        // last call. Release each independent owned output exactly once.
        unsafe {
            let escaped = rt_term_escape(raw);
            assert_eq!(
                string_as_str(escaped.cast()),
                "x\\x1B[0m\\r\\n\\t\\x00\\x7F\\x80\\x9F"
            );
            assert!(rt_term_escape(text).is_null());
            assert_eq!(rt_term_columns(text, 0), 5);
            assert_eq!(rt_term_prefix(text, 2, 0), 3);
            assert_eq!(rt_term_prefix(text, 3, 0), "e\u{301}👩🏽‍💻".len() as i64);
            let mask = rt_term_boundaries(text);
            let markers = super::super::input::Input::from_slot(&mask.cast_const())
                .bytes()
                .to_vec();
            assert_eq!(markers.iter().filter(|&&b| b == 1).count(), 3);
            rt_rc_dec(mask);
            rt_rc_dec(escaped);
            rt_rc_dec(raw);
            rt_rc_dec(text);
        }
    }

    #[test]
    fn terminal_quantization_is_deterministic() {
        assert_eq!(nearest(256, -1, 0, 1), 196);
        assert_eq!(nearest(0, 255, 0, 0), 10);
        assert_eq!(basic(196), 9);
        assert_eq!(columns(Ok("·"), 0), 1);
        assert_eq!(columns(Ok("·"), 1), 2);
        for n in 0..=u8::MAX {
            assert!((0..16).contains(&basic(n.into())));
        }
    }
}
