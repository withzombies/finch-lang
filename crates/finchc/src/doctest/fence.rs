//! The same ASCII prefix rules apply when opening a Markdown code
//! block and when looking for its end. The suffix can contain Unicode.

/// Return the byte after the run of markers. The first four columns are
/// the only places where a fence can start. Both markers are one byte.
#[inline]
#[cfg_attr(kani, kani::ensures(|end: &Option<usize>| valid_end(indent, marker, width, *end)))]
fn fence_end(indent: usize, marker: u8, width: usize) -> Option<usize> {
    if indent > 3 || !matches!(marker, b'`' | b'~') || width < 3 {
        return None;
    }
    indent.checked_add(width)
}

fn prefix(line: &str) -> Option<(char, usize, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let marker = *line.as_bytes().get(indent)?;
    let width = line.as_bytes()[indent..]
        .iter()
        .take_while(|&&b| b == marker)
        .count();
    let end = fence_end(indent, marker, width)?;
    Some((char::from(marker), width, line.get(end..)?))
}

pub(super) fn parse_opening_fence(line: &str) -> Option<(char, usize, &str)> {
    let (marker, width, info) = prefix(line)?;
    if marker == '`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some((marker, width, info))
}

pub(super) fn is_closing_fence(line: &str, opener: char, minimum: usize) -> bool {
    let Some((marker, width, tail)) = prefix(line) else {
        return false;
    };
    marker == opener && width >= minimum && tail.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

#[cfg(kani)]
fn valid_end(indent: usize, marker: u8, width: usize, end: Option<usize>) -> bool {
    let legal = indent < 4 && width >= 3 && (marker == b'~' || marker == b'`');
    match end {
        Some(n) => legal && n.checked_sub(width) == Some(indent),
        None => !legal || width > usize::MAX - indent,
    }
}
#[cfg(kani)]
#[kani::proof_for_contract(fence_end)]
fn proof_fence_end() {
    let indent: usize = kani::any();
    let marker: u8 = kani::any();
    let width: usize = kani::any();
    let end = fence_end(indent, marker, width);
    kani::cover!(
        indent == 3 && marker == b'`' && end == Some(6),
        "last valid indent"
    );
    kani::cover!(
        indent == 0 && marker == b'~' && end == Some(usize::MAX),
        "last byte"
    );
    kani::cover!(
        indent == 4 && marker == b'~' && width == 3 && end.is_none(),
        "indented code"
    );
    kani::cover!(
        indent == 1 && marker == b'`' && width == usize::MAX && end.is_none(),
        "overflow"
    );
    kani::cover!(
        indent == 0 && marker == b'-' && width == 3 && end.is_none(),
        "wrong marker"
    );
}

#[cfg(any(kani, test))]
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(not(kani), test)]
fn proof_fence_pair() {
    #[cfg(kani)]
    check_closer(kani::any(), kani::any());
    #[cfg(not(kani))]
    for marker in ['`', '~', '水'] {
        for width in [3, 4, 5, usize::MAX] {
            check_closer(marker, width);
        }
    }
}

#[cfg(any(kani, test))]
fn check_closer(marker: char, minimum: usize) {
    let line = "   ~~~~\t";
    let open = parse_opening_fence(line);
    assert!(open == Some(('~', 4, "\t")), "fence lost its suffix");
    let closes = is_closing_fence(line, marker, minimum);
    assert!(
        closes == (marker == '~' && minimum <= 4),
        "wrong closing fence"
    );
    #[cfg(kani)]
    {
        kani::cover!(minimum == 4 && closes, "equal length");
        kani::cover!(marker == '~' && minimum == 5 && !closes, "too short");
        kani::cover!(marker == '`' && minimum == 3 && !closes, "wrong marker");
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn code_fences_respect_indentation_and_unicode_info() {
    assert_eq!(parse_opening_fence("   ```水"), Some(('`', 3, "水")));
    assert_eq!(parse_opening_fence("~~~a`b"), Some(('~', 3, "a`b")));
    for line in ["", "    ", "    ~~~", "~~", "```a`b", "水水水", "\t~~~"] {
        assert!(parse_opening_fence(line).is_none(), "{line:?}");
    }
    assert!(is_closing_fence(" ```` \t", '`', 3));
    assert!(!is_closing_fence("~~~水", '~', 3));
    assert!(!is_closing_fence("    ~~~", '~', 3));
    assert!(!is_closing_fence("~~~\u{a0}", '~', 3));
}
