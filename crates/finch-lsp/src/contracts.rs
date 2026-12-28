//! UTF-16 columns in diagnostics and unsaved editor buffers.
use crate::position::utf16_pos_to_byte_offset_str;
use crate::protocol::Position;

// Count UTF-16 units from UTF-8 leading bytes, independently of
// char_indices and len_utf16. Inputs are Rust str, so all scalars are valid.
#[cfg(not(kani))]
fn contains_column(line: &str, column: u32, at: usize) -> bool {
    if !line.is_char_boundary(at) {
        return false;
    }
    let bytes = line.as_bytes();
    let mut before = 0;
    let mut i = 0;
    while i < at {
        let width = bytes[i].leading_ones() as usize;
        before += if width == 4 { 2 } else { 1 };
        i += width.max(1);
    }
    let column = column as usize;
    // A scalar start may also represent the second half of a pair.
    before <= column
        && (at == bytes.len() || before == column || (bytes[at] >= 0xf0 && before + 1 == column))
}

#[cfg_attr(kani, kani::proof_for_contract(crate::position::after_scalar))]
#[cfg_attr(not(kani), test)]
fn proof_line_column_contract() {
    #[cfg(kani)]
    {
        let ch: char = kani::any();
        let remaining: usize = kani::any();
        let next = crate::position::after_scalar(remaining, ch);
        kani::cover!(remaining == 0 && next.is_none(), "at scalar start");
        kani::cover!(ch == 'é' && next == Some(0), "after a two-byte scalar");
        kani::cover!(ch == '水' && next == Some(0), "after a three-byte scalar");
        kani::cover!(remaining == 1 && ch == '🦀' && next.is_none(), "split pair");
        kani::cover!(
            remaining == usize::MAX && next == Some(usize::MAX - 2),
            "past end"
        );
    }
    #[cfg(not(kani))]
    for line in ["", "é", "水", "x🦀", "🦀x", "水🦀", "aé水🦀"] {
        for column in [0, 1, 2, 3, 4, u32::MAX] {
            assert!(contains_column(
                line,
                column,
                crate::position::line_byte_offset(line, column)
            ));
        }
    }
}

// Check at the editor boundary too. Byte five starts CRLF and seven
// starts the next line. Neither byte of the terminator is a column.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(not(kani), test)]
fn proof_incremental_edit_coordinates() {
    // Constant lines keep the scan for a line end out of the solver.
    #[cfg(kani)]
    match kani::any::<u32>() {
        0 => check_editor(0, kani::any()),
        1 => check_editor(1, kani::any()),
        line => check_editor(line, kani::any()),
    }
    #[cfg(not(kani))]
    for line in [0, 1, 2, u32::MAX] {
        for column in [0, 1, 2, 3, 4, u32::MAX] {
            check_editor(line, column);
        }
    }
}

fn check_editor(line: u32, column: u32) {
    let expected = match (line, column) {
        (0, 0) => 0,
        (0, 1 | 2) => 1,
        (0, _) => 5,
        (1, 0) => 7,
        _ => 8,
    };
    let actual = utf16_pos_to_byte_offset_str("a🦀\r\nb", Position::new(line, column));
    assert!(actual == expected, "incorrect UTF-16 edit boundary");
    #[cfg(kani)]
    {
        kani::cover!(
            line == 0 && column == 2 && actual == 1,
            "mid-surrogate edit"
        );
        kani::cover!(
            line == 0 && column == u32::MAX && actual == 5,
            "exclude CRLF"
        );
        kani::cover!(line == 1 && column == 0 && actual == 7, "next line");
        kani::cover!(line == u32::MAX && actual == 8, "past EOF");
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn diagnostics_and_unsaved_edits_agree_on_full_width_text() -> Result<(), &'static str> {
    use crate::position::{apply_range_edit, utf16_to_byte_pos};
    use crate::protocol::Range;
    use finch_diagnostics::SourceMap;
    let mut source = "Ａ界🦀\r\nＢ".to_owned();
    let mut map = SourceMap::new();
    let file_id = map.add_file("wide.finch", source.clone());
    let file = map.get(file_id).ok_or("missing registered source file")?;
    for (line, column, expected) in [
        (0, 0, 0),
        (0, 1, 3),
        (0, 2, 6),
        (0, 3, 6),
        (0, 4, 10),
        (0, u32::MAX, 10),
        (1, 0, 12),
        (1, 1, 15),
        (u32::MAX, u32::MAX, 15),
    ] {
        let pos = Position::new(line, column);
        assert_eq!(utf16_pos_to_byte_offset_str(&source, pos), expected);
        assert_eq!(utf16_to_byte_pos(file, pos).to_usize(), expected);
    }
    apply_range_edit(
        &mut source,
        Range::new(Position::new(0, 3), Position::new(0, u32::MAX)),
        "心",
    );
    assert_eq!(source, "Ａ界心\r\nＢ");
    Ok(())
}
