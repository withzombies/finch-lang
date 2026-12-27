use super::*;

/// Make `list` smaller while `fails` says so, and return the result.
fn smallest(list: Vec<Choice>, fails: impl Fn(&[Choice]) -> bool) -> (Vec<Choice>, usize) {
    assert!(fails(&list));
    let mut smaller = Smaller::new(list);
    while let Some(proposed) = smaller.propose() {
        if fails(&proposed) {
            assert!(smaller.accept(proposed));
        } else {
            smaller.reject();
        }
    }
    (smaller.best.list, smaller.tries)
}

fn int(value: i64) -> Choice {
    Choice::Int {
        low: -1000,
        high: 1000,
        value,
    }
}

const ITEM: Choice = Choice::Item { list: 1 };
const END: Choice = Choice::End { list: 1 };

/// A list of integers, as a test would draw it.
fn items(values: &[i64]) -> Vec<Choice> {
    let items = values.iter().flat_map(|value| [ITEM, int(*value)]);
    items.chain([END]).collect()
}

fn values(list: &[Choice]) -> Vec<i64> {
    let value = |choice: &Choice| match choice {
        Choice::Int { value, .. } => Some(*value),
        _ => None,
    };
    list.iter().filter_map(value).collect()
}

fn text(value: &str) -> Choice {
    Choice::Text {
        most: 99,
        value: value.into(),
    }
}

#[test]
fn only_the_items_that_matter_stay_and_they_get_small() {
    let start = items(&[4, -900, 77, 500, 3, 501, 8, 9]);
    let large = |list: &[Choice]| values(list).iter().filter(|n| **n > 76).count() > 1;
    let (list, tries) = smallest(start, large);
    assert_eq!(values(&list), [77, 77]);
    assert!(tries < 100, "{tries}");
    // The sign goes too, if it does not matter.
    let start = items(&[4, -900, 77]);
    let far = |list: &[Choice]| values(list).iter().any(|n| n.abs() > 100);
    assert_eq!(values(&smallest(start, far).0), [101]);
    let negative = |list: &[Choice]| values(list).iter().any(|n| *n < -100);
    assert_eq!(values(&smallest(items(&[4, -900, 77]), negative).0), [-101]);
}

#[test]
fn a_sum_takes_from_one_number_and_gives_to_the_next() {
    let sum = |list: &[Choice]| values(list).iter().sum::<i64>() > 1500;
    for start in [
        &[700, 900][..],
        &[300, 700, 600],
        &[999, 2, 3, 400, 400, 900],
    ] {
        assert_eq!(values(&smallest(items(start), sum).0), [501, 1000]);
    }
}

#[test]
fn equal_parts_get_smaller_together() {
    let same = |list: &[Choice]| {
        let values = values(list);
        values.len() == 2 && values[0] == values[1]
    };
    assert_eq!(values(&smallest(vec![int(640), int(640)], same).0), [0, 0]);
    let names = |list: &[Choice]| match list {
        [Choice::Text { value: a, .. }, Choice::Text { value: b, .. }] => a == b && a.len() > 1,
        _ => false,
    };
    let (list, _) = smallest(vec![text("wr~n"), text("wr~n")], names);
    assert_eq!(list, [text("aa"), text("aa")]);
}

#[test]
fn a_text_and_bytes_get_short_and_then_simple() {
    let has_slash = |list: &[Choice]| matches!(list, [Choice::Text { value, .. }] if value.contains('/') && value.len() > 1);
    let (list, tries) = smallest(vec![text("ab🐦/\n/c//xyz")], has_slash);
    assert_eq!(list, [text("/a")]);
    assert!(tries < 60, "{tries}");
    let bytes = |value: &[u8]| Choice::Bytes {
        most: 4096,
        value: value.to_vec(),
    };
    let high = |list: &[Choice]| matches!(list, [Choice::Bytes { value, .. }] if value.iter().any(|b| *b > 0x7f));
    let start: Vec<u8> = (0..4096).map(|n| (n % 251) as u8).collect();
    let (list, tries) = smallest(vec![bytes(&start)], high);
    assert_eq!(list, [bytes(&[0x80])]);
    assert!(tries < 60, "{tries}");
}

#[test]
fn a_float_becomes_whole_or_short() {
    use finch_abi::draws::FloatLimits;
    let float = |low, high, value| Choice::Float {
        limits: FloatLimits::Range { low, high },
        value,
    };
    let above = |limit: f64| move |list: &[Choice]| matches!(list, [Choice::Float { value, .. }] if *value > limit);
    let (list, _) = smallest(vec![float(0.0, 1e9, 731.234)], above(3.2));
    assert_eq!(list, [float(0.0, 1e9, 4.0)]);
    let (list, _) = smallest(vec![float(0.1, 0.9, 0.7312)], above(0.3));
    assert_eq!(list, [float(0.1, 0.9, 0.5)]);
    let any = |value| Choice::Float {
        limits: FloatLimits::Any,
        value,
    };
    assert_eq!(smallest(vec![any(1e300)], above(9.0)).0, [any(10.0)]);
    let is_nan = |list: &[Choice]| matches!(list, [Choice::Float { value, .. }] if value.is_nan());
    let (list, tries) = smallest(vec![any(f64::NAN)], is_nan);
    assert!(is_nan(&list) && tries < 100, "{tries}");
}

/// Items of an inner list belong to an item of the outer one. A loop that
/// somebody left has no end of its own.
#[test]
fn the_items_of_each_list_are_found() {
    let item = |list| Choice::Item { list };
    let end = |list| Choice::End { list };
    let list = [
        item(1),
        item(2),
        int(1),
        item(2),
        end(2),
        item(1),
        item(3),
        item(3),
        end(1),
        int(3),
    ];
    let ranges: Vec<_> = sequences(&list)
        .into_iter()
        .map(|sequence| match sequence {
            Sequence::Items(items) => items,
            Sequence::Elements { .. } => Vec::new(),
        })
        .collect();
    assert_eq!(
        ranges,
        [vec![0..5, 5..8], vec![1..3, 3..4], vec![6..7, 7..8]]
    );
}

/// The runner tries many lists at once and forgets those after the first that
/// fails. A copy that hears the same answers proposes the same lists.
#[test]
fn a_copy_proposes_the_same_lists() {
    let mut smaller = Smaller::new(items(&[700, 900, 3]));
    for _ in 0..5 {
        let mut copy = smaller.clone();
        let ahead: Vec<_> = (0..4)
            .map_while(|_| {
                let proposed = copy.propose();
                copy.reject();
                proposed
            })
            .collect();
        for expected in ahead {
            assert_eq!(smaller.propose(), Some(expected));
            smaller.reject();
        }
    }
}
