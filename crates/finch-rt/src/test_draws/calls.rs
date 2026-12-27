//! The calls that the module `testing` makes for a `testing.Draw`.

use finch_abi::draws::FloatLimits;
use finch_abi::test_case::RecordKind;

use super::{draw, drawing};
use crate::batteries::input::{Flag, Input, NewBytes, NewText, buffer_export};
use crate::batteries_sys::wire_sys::alloc_u8_array_handle;
use crate::collections::string::string_from_str;
use crate::sched::callers::Way;
use crate::test_log::record_bytes;

/// A number from `low` through `high`. Every one is as likely as any other if
/// `is_even`. Otherwise the ends, zero and small numbers come more often.
#[builtin("testing", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_int(low: i64, high: i64, is_even: Flag) -> i64 {
    draw(|current| {
        current.int(low, high, |dice| match is_even {
            0 => dice.int(low, high),
            _ => dice.even(low, high),
        })
    })
}

/// `draw.float`, or `draw.anyFloat` without limits.
#[builtin("testing", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_float(low: f64, high: f64, is_any: Flag) -> f64 {
    let limits = if is_any == 0 {
        FloatLimits::Range { low, high }
    } else {
        FloatLimits::Any
    };
    draw(|current| current.float(limits))
}

/// `draw.text`, of at most `most` Unicode scalars.
#[builtin("testing", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_text(most: i64) -> NewText {
    let most = u64::try_from(most).unwrap_or(0);
    string_from_str(&draw(|current| current.text(most))).cast()
}

/// `draw.bytes`.
#[builtin("testing", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_bytes(most: i64) -> NewBytes {
    let most = u64::try_from(most).unwrap_or(0);
    alloc_u8_array_handle(&draw(|current| current.bytes(most)))
}

/// Whether the list `list` of this try gets one more item, when `left` more are
/// allowed.
#[builtin("testing", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_more(list: i64, left: i64) -> Flag {
    let [list, left] = [list, left].map(|number| u64::try_from(number).unwrap_or(0));
    u8::from(draw(|current| current.more(list, left)))
}

/// How many drawn values the report shows so far, or -1 if there will be no
/// report. Then nobody has to turn values into text.
#[builtin("testing", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_draw_shown() -> i64 {
    let drawing = drawing();
    let current = drawing.as_ref().map(|drawing| &drawing.current);
    current
        .filter(|current| current.traces)
        .map_or(-1, |current| current.shown.cast_signed())
}

buffer_export! {
    /// Show `text` as the value that the caller drew. It takes the place of the
    /// parts that were shown since `rt_draw_shown` gave `first`.
    #[builtin("testing", Allocate, names_caller)]
    fn rt_draw_show(first: i64, text: raw_text) -> i64 => show;
}

/// A list shows its parts until it is complete. More of them than this only make
/// the records long.
const MOST_SHOWN: u64 = 1000;
/// Enough to copy a whole case, and not enough to fill a screen many times.
const LONGEST_SHOWN: usize = 4096;

fn show(first: i64, text: Input<'_>) -> i64 {
    let Ok(first) = u64::try_from(first) else {
        return 0;
    };
    if first >= MOST_SHOWN {
        return 0;
    }
    let text = text.text().unwrap_or_default();
    let mut cut = LONGEST_SHOWN.min(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let place = Way::here(false).place.map(|place| format!("{place}: "));
    let line = format!(
        "{}{}{}",
        place.unwrap_or_default(),
        text.get(..cut).unwrap_or_default(),
        if cut < text.len() { "…" } else { "" }
    );
    let mut bytes = first.to_le_bytes().to_vec();
    bytes.extend(line.as_bytes());
    record_bytes(RecordKind::Drawn, &bytes);
    if let Some(drawing) = drawing().as_mut() {
        drawing.current.shown = first + 1;
    }
    0
}
