use super::{Label, LabelSlot, match_label_slots, overlaps};
use std::collections::BTreeMap;

type Slot = LabelSlot<'static>;
type Name = Label<'static>;

fn signatures(labels: &[Name], length: usize) -> Vec<Vec<Slot>> {
    let mut result = vec![vec![]];
    let mut start = 0;
    for _ in 0..length {
        let end = result.len();
        for i in start..end {
            for &label in labels {
                for optional in [false, true] {
                    let mut sig = result[i].clone();
                    sig.push(LabelSlot {
                        label,
                        optional,
                        variadic: false,
                    });
                    result.push(sig);
                }
            }
        }
        start = end;
    }
    result
}

// The old declaration check, intentionally limited to very short signatures.
fn compare_overlaps(group: &[Vec<Slot>]) {
    let mut claimed = BTreeMap::new();
    let mut expected = BTreeMap::new();
    for (id, params) in group.iter().enumerate() {
        let mut selectors = vec![Vec::new()];
        for slot in params {
            let mut next = Vec::new();
            for mut prefix in selectors {
                if slot.optional {
                    next.push(prefix.clone());
                }
                prefix.push(slot.label);
                next.push(prefix);
            }
            selectors = next;
        }
        selectors.sort();
        selectors.dedup();
        for selector in selectors {
            let first = *claimed.entry(selector.clone()).or_insert(id);
            if first != id {
                expected.entry((first, id)).or_insert(selector);
            }
        }
    }
    let mut actual = BTreeMap::new();
    overlaps(group, |first, id, witness| {
        assert!(actual.insert((first, id), witness.to_vec()).is_none());
    });
    assert_eq!(expected, actual, "{group:?}");
}

#[test]
fn declaration_pairs_preserve_lexicographically_first_witness() {
    let sigs = signatures(&[None, Some("a"), Some("b")], 3);
    for a in &sigs {
        for b in &sigs {
            compare_overlaps(&[a.clone(), b.clone()]);
        }
    }
}

#[test]
fn groups_of_three_report_the_first_owner_of_each_selector() {
    let sigs = signatures(&[None, Some("a")], 2);
    for a in &sigs {
        for b in &sigs {
            for c in &sigs {
                compare_overlaps(&[a.clone(), b.clone(), c.clone()]);
            }
        }
    }
}

// Model the original call matcher. Try the shortest fixed prefix first,
// then fill its slots left-to-right, preferring to consume each argument.
fn reference_match(params: &[Slot], args: &[Name]) -> Option<Vec<usize>> {
    fn bind(params: &[Slot], args: &[Name], i: usize, mapping: &mut Vec<usize>) -> bool {
        let Some(param) = params.get(i) else {
            return args.is_empty();
        };
        if let Some((head, rest)) = args.split_first()
            && param.label == *head
        {
            mapping.push(i);
            if bind(params, rest, i + 1, mapping) {
                return true;
            }
            mapping.pop();
        }
        param.optional && bind(params, args, i + 1, mapping)
    }
    if let Some((tail, prefix)) = params.split_last()
        && tail.variadic
    {
        for k in 0..=args.len() {
            if let Some((head, rest)) = args[k..].split_first()
                && (*head != tail.label || rest.iter().any(Option::is_some))
            {
                continue;
            }
            let mut mapping = Vec::new();
            if bind(prefix, &args[..k], 0, &mut mapping) {
                mapping.resize(args.len(), prefix.len());
                return Some(mapping);
            }
        }
        return None;
    }
    let mut mapping = Vec::new();
    bind(params, args, 0, &mut mapping).then_some(mapping)
}

fn matched(params: &[Slot], args: &[Name]) -> Option<Vec<usize>> {
    let mut indices = vec![usize::MAX; args.len()];
    match_label_slots(params.len(), |i| params[i], args, &mut indices).then_some(indices)
}

#[test]
fn argument_mappings_match_backtracking_including_variadic_tails() {
    let alphabet = [None, Some("a"), Some("b")];
    let calls: Vec<Vec<Name>> = signatures(&alphabet, 4)
        .iter()
        .filter(|params| params.iter().all(|p| !p.optional))
        .map(|params| params.iter().map(|p| p.label).collect())
        .collect();
    for mut params in signatures(&alphabet, 3) {
        for variadic in [false, true] {
            if let Some(last) = params.last_mut() {
                last.variadic = variadic;
            }
            for args in &calls {
                assert_eq!(
                    matched(&params, args),
                    reference_match(&params, args),
                    "{params:?} {args:?}"
                );
            }
        }
    }
}

#[test]
fn missing_required_label_after_many_repeated_optional_labels() {
    let mut params = vec![
        Slot {
            label: None,
            optional: true,
            variadic: false
        };
        96
    ];
    params.push(Slot {
        label: Some("end"),
        optional: false,
        variadic: false,
    });
    assert_eq!(matched(&params, &[None; 48]), None);
}
