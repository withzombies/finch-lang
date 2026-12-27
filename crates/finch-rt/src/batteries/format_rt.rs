//! Borrow native inputs, render one field and return one owned Finch string.

use finch_abi::ObjHeader;
use finch_text::Field;

use super::input::{Input, NewText, buffer_export};
use crate::collections::string::string_from_str;

buffer_export! {
    #[builtin("fmt", Allocate)]
    fn rt_format_int(
        value: i64,
        flags: i64,
        fill: raw_text,
        width: i64,
        precision: i64,
    ) -> NewText => format_int;
}
buffer_export! {
    #[builtin("fmt", Allocate)]
    fn rt_format_float(
        value: f64,
        flags: i64,
        fill: raw_text,
        width: i64,
        precision: i64,
    ) -> NewText => format_float;
}
buffer_export! {
    #[builtin("fmt", Allocate)]
    fn rt_format_text(
        value: raw_text,
        flags: i64,
        fill: raw_text,
        width: i64,
        precision: i64,
    ) -> NewText => format_text;
}

fn render(
    flags: i64,
    fill: Input<'_>,
    width: i64,
    precision: i64,
    format: impl FnOnce(&Field<'_>) -> Option<String>,
) -> *mut ObjHeader {
    let result = fill
        .text()
        .ok()
        .and_then(|fill| Field::new(flags, fill, width, precision))
        .and_then(|field| format(&field));
    let Some(result) = result else {
        crate::trap::format_size()
    };
    string_from_str(&result).cast()
}

fn format_int(
    value: i64,
    flags: i64,
    fill: Input<'_>,
    width: i64,
    precision: i64,
) -> *mut ObjHeader {
    render(flags, fill, width, precision, |field| field.integer(value))
}

fn format_float(
    value: f64,
    flags: i64,
    fill: Input<'_>,
    width: i64,
    precision: i64,
) -> *mut ObjHeader {
    render(flags, fill, width, precision, |field| field.float(value))
}

fn format_text(
    value: Input<'_>,
    flags: i64,
    fill: Input<'_>,
    width: i64,
    precision: i64,
) -> *mut ObjHeader {
    render(flags, fill, width, precision, |field| {
        field.text(value.text().ok()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_dec;
    use crate::batteries_sys::wire_sys::read_string_handle;

    use finch_abi::formatting::FormatFlags;

    #[test]
    fn miri_exported_fields_borrow_inputs_and_return_owned_text() {
        let fill = string_from_str(" ").cast::<ObjHeader>();
        let source = string_from_str("x\n").cast::<ObjHeader>();
        let quote = FormatFlags {
            quote: true,
            ..FormatFlags::default()
        };
        // SAFETY: Every input remains live for all calls. Each nonempty
        // returned string has one owned reference, released after inspection.
        // KANI: proof_battery_input_adapter
        unsafe {
            for (output, expected) in [
                (
                    rt_format_text(source, quote.encode(), fill, 0, -1),
                    "\"x\\n\"",
                ),
                (
                    rt_format_int(i64::MIN, 0, fill, 0, -1),
                    "-9223372036854775808",
                ),
                (rt_format_float(0.5, 0, fill, 0, -1), "0.5"),
            ] {
                assert_eq!(read_string_handle(output).as_deref(), Ok(expected));
                rt_rc_dec(output);
            }
            rt_rc_dec(fill);
            rt_rc_dec(source);
        }
    }
}
