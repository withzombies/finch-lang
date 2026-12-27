//! Search for a run of bytes inside binary data (`stdlib/http/multipart.finch`).
//!
//! The data often comes from a stranger, so the work must not depend on what
//! the bytes are. The search never looks at a byte of the data twice after a
//! failed match. It uses the Knuth-Morris-Pratt table instead: for each prefix
//! of the needle, how much of its end is also its beginning.

use super::input::buffer_export;

buffer_export! {
    /// Where the needle first begins at or after `from`. A miss, or a `from`
    /// outside the data, is -1. An empty needle begins at `from`.
    #[builtin("http", Allocate)]
    fn rt_bytes_find(data: bytes, needle: bytes, from: i64) -> i64 => find_bytes;
}

pub(crate) fn find_bytes(data: &[u8], needle: &[u8], from: i64) -> i64 {
    let tail = usize::try_from(from)
        .ok()
        .and_then(|start| data.get(start..));
    let found = tail.and_then(|tail| search(tail, needle, || ()));
    // The sum is an index into a slice, so it fits a signed word.
    found.map_or(-1, |offset| from + offset as i64)
}

/// `step` runs once for each comparison, so that a test can count the work.
fn search(data: &[u8], needle: &[u8], mut step: impl FnMut()) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let borders = borders(needle, &mut step);
    let mut matched = 0;
    for (index, &byte) in data.iter().enumerate() {
        matched = extend(needle, &borders, matched, byte, &mut step);
        if matched == needle.len() {
            return Some(index + 1 - matched);
        }
    }
    None
}

/// Entry `i` is the length of the longest proper prefix of `needle[..=i]`
/// that is also its suffix.
fn borders(needle: &[u8], step: &mut impl FnMut()) -> Vec<usize> {
    let mut table = Vec::with_capacity(needle.len());
    table.push(0);
    let mut matched = 0;
    for &byte in needle.iter().skip(1) {
        matched = extend(needle, &table, matched, byte, step);
        table.push(matched);
    }
    table
}

/// How much of the needle ends at `byte`, if `matched` bytes ended before it.
/// Each extra round shortens the match, and each byte lengthens it by at most
/// one, so all rounds together are at most twice the number of bytes.
#[inline]
fn extend(
    needle: &[u8],
    table: &[usize],
    mut matched: usize,
    byte: u8,
    step: &mut impl FnMut(),
) -> usize {
    loop {
        step();
        if needle.get(matched) == Some(&byte) {
            return matched + 1;
        }
        let Some(shorter) = matched.checked_sub(1).and_then(|last| table.get(last)) else {
            return 0;
        };
        matched = *shorter;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected(data: &[u8], needle: &[u8], from: usize) -> i64 {
        (from..=data.len())
            .find(|&i| data[i..].starts_with(needle))
            .map_or(-1, |i| i as i64)
    }

    #[test]
    fn miri_byte_search_agrees_with_every_start() {
        // Every text of up to five letters over two, and every needle up to three.
        let words = |longest: u32| {
            (0..=longest).flat_map(|n| {
                (0..1_u32 << n).map(move |bits| {
                    (0..n)
                        .map(|i| if bits >> i & 1 == 0 { b'\r' } else { 0 })
                        .collect::<Vec<u8>>()
                })
            })
        };
        for data in words(if cfg!(miri) { 4 } else { 9 }) {
            for needle in words(if cfg!(miri) { 3 } else { 5 }) {
                for from in 0..=data.len() {
                    let found = find_bytes(&data, &needle, from as i64);
                    assert_eq!(
                        found,
                        expected(&data, &needle, from),
                        "{data:?} {needle:?} {from}"
                    );
                }
            }
        }
        for from in [-1, i64::MIN, 4, i64::MAX] {
            assert_eq!(find_bytes(b"abc", b"", from), -1);
        }
    }

    #[test]
    fn the_work_for_each_byte_is_bounded_whatever_the_bytes_are() {
        let size = if cfg!(miri) { 512 } else { 1 << 16 };
        let mark = [b"\r\n--".as_slice(), &[b'-'; 70]].concat();
        let near = &mark[..mark.len() - 1];
        let repeat = |piece: &[u8]| piece.iter().copied().cycle().take(size).collect::<Vec<_>>();
        for needle in [mark.as_slice(), &[0; 74], b"\r", b"aabaaab"] {
            for data in [
                repeat(b"\0"),
                repeat(b"\r"),
                repeat(b"\r\n"),
                repeat(b"\r\n--"),
                repeat(near),
                repeat(&[&[0; 73], b"x".as_slice()].concat()),
                repeat(b"aabaaaa"),
            ] {
                let mut steps = 0;
                let found = search(&data, needle, || steps += 1);
                assert!(steps <= 2 * (data.len() + needle.len()), "{steps}");
                let naive = expected(&data, needle, 0);
                assert_eq!(found.map_or(-1, |i| i as i64), naive);
            }
        }
    }
}
