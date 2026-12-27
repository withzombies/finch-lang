//! Ordered labels and defaults. Neither declaration overlap nor call matching
//! needs to inspect parameter types, expression trees or default values.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use crate::collect::ParamSig;

type Label<'a> = Option<&'a str>;
type Positions = Vec<(usize, usize)>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct LabelSlot<'a> {
    pub(crate) label: Label<'a>,
    pub(crate) optional: bool,
    pub(crate) variadic: bool,
}

impl LabelSlot<'_> {
    fn matches(self, arg: &Option<impl AsRef<str>>) -> bool {
        self.label == arg.as_ref().map(AsRef::as_ref)
    }
}

impl<'a> From<&'a ParamSig> for LabelSlot<'a> {
    fn from(p: &'a ParamSig) -> Self {
        Self {
            label: p.ext_label.as_deref(),
            optional: p.default_expr.is_some() || p.default_const.is_some(),
            variadic: p.is_variadic,
        }
    }
}

/// When every selector has a required final label, only declarations with
/// the same ending can overlap. Separate them before walking optional
/// prefixes, which can otherwise produce a different subset of declarations
/// for every combination of supplied labels.
fn overlap_groups(signatures: &[Vec<LabelSlot<'_>>]) -> Vec<Positions> {
    let mut groups = BTreeMap::<_, Positions>::new();
    for (id, params) in signatures.iter().enumerate() {
        let Some(last) = params.last().filter(|p| !p.optional) else {
            return vec![(0..signatures.len()).map(|i| (i, 0)).collect()];
        };
        groups.entry(last.label).or_default().push((id, 0));
    }
    groups.into_values().filter(|g| g.len() > 1).collect()
}

pub(super) fn overlaps<'a>(
    signatures: &[Vec<LabelSlot<'a>>],
    mut report: impl FnMut(usize, usize, &[Label<'a>]),
) {
    let mut groups = overlap_groups(signatures);
    if groups.len() == 1 {
        return walk_overlaps(signatures, groups.remove(0), report);
    }
    // Different endings can interleave in selector order. Preserve that
    // order, and declaration order for diagnostics about the same selector.
    let mut conflicts = Vec::new();
    for group in groups {
        walk_overlaps(signatures, group, |first, current, prefix| {
            conflicts.push((first, current, prefix.to_vec()));
        });
    }
    conflicts.sort_by(|a, b| a.2.cmp(&b.2));
    for (first, current, prefix) in conflicts {
        report(first, current, &prefix);
    }
}

/// Walk all declarations in a group together. A position is a declaration
/// index and the first slot still available after the current prefix. Only
/// defaults may be skipped here. A variadic has one declared label even
/// though an actual call can supply any number of values for it.
///
/// Two prefixes reaching the same set of positions have identical possible
/// endings. Visit that set once, in lexicographic order, to keep the first
/// witness for each pair. A selector is claimed by its earliest declaration.
fn walk_overlaps<'a>(
    signatures: &[Vec<LabelSlot<'a>>],
    start: Positions,
    mut report: impl FnMut(usize, usize, &[Label<'a>]),
) {
    let mut stack = vec![(0, None, start)];
    let mut prefix = Vec::new();
    let mut visited = HashSet::new();
    let mut reported = HashSet::new();
    while let Some((depth, label, positions)) = stack.pop() {
        if visited.contains(&positions) {
            continue;
        }
        if depth > 0 {
            prefix.truncate(depth - 1);
            prefix.push(label);
        }

        let mut owner = None;
        let mut next = BTreeMap::<Label<'_>, Positions>::new();
        // Positions are in declaration and slot order. Repeated labels can
        // point into the same run of defaults, so visit each slot only once.
        let mut covered = None;
        for &(decl, start) in &positions {
            if covered.is_some_and(|(id, end)| decl == id && start <= end) {
                continue;
            }
            let params = &signatures[decl];
            let mut i = start;
            while let Some(p) = params.get(i) {
                next.entry(p.label).or_default().push((decl, i + 1));
                if !p.optional {
                    break;
                }
                i += 1;
            }
            covered = Some((decl, i));
            if i == params.len() {
                let first = *owner.get_or_insert(decl);
                if first != decl && reported.insert((first, decl)) {
                    report(first, decl, &prefix);
                }
            }
        }
        visited.insert(positions);
        for (label, positions) in next.into_iter().rev() {
            // A single remaining declaration can no longer overlap another.
            if let [(first, _), .., (last, _)] = positions.as_slice()
                && first != last
            {
                stack.push((depth + 1, label, positions));
            }
        }
    }
}

/// A nonempty variadic tail has a label on its first argument only.
fn accepts_tail(tail: Option<LabelSlot<'_>>, args: &[Option<impl AsRef<str>>]) -> bool {
    let Some((first, rest)) = args.split_first() else {
        return true;
    };
    tail.is_some_and(|p| p.matches(first)) && rest.iter().all(Option::is_none)
}

/// Where a call first departs from one declaration, for a diagnostic: the
/// number of arguments that fit in order, skipping defaults, and the
/// parameter that the next argument, or the end of the call, fails to supply.
pub(crate) fn first_label_fault<'a>(
    slots: &[LabelSlot<'a>],
    args: &[Option<impl AsRef<str>>],
) -> (usize, Option<LabelSlot<'a>>) {
    let mut rest = slots.iter().copied();
    for (i, arg) in args.iter().enumerate() {
        match rest.find(|p| p.matches(arg) || !p.optional) {
            Some(p) if p.matches(arg) => {}
            fault => return (i, fault),
        }
    }
    (args.len(), rest.find(|p| !(p.optional || p.variadic)))
}

/// Match a call without enumerating the subsets of omitted defaults.
/// Keep the common fixed-arity and required-prefix cases allocation-free.
pub(crate) fn match_label_slots<'a>(
    count: usize,
    slot: impl Fn(usize) -> LabelSlot<'a>,
    args: &[Option<impl AsRef<str>>],
    indices: &mut [usize],
) -> bool {
    if args.len() != indices.len() {
        return false;
    }
    let tail = count.checked_sub(1).map(&slot).filter(|p| p.variadic);
    let fixed = count - usize::from(tail.is_some());
    if tail.is_none() && args.len() > fixed {
        return false;
    }
    // The first successful left-to-right match is preferred. A default
    // with a different label can only be skipped. Reconsider a matching
    // default only if a later required slot fails, or a variadic could
    // start earlier. The prefix before that first choice is already final.
    let may_skip = args.len() < fixed || tail.is_some();
    let mut choice = None;
    let mut arg = 0;
    for i in 0..fixed {
        let p = slot(i);
        let matches = args.get(arg).is_some_and(|label| p.matches(label));
        if may_skip && p.optional {
            if !matches {
                continue;
            }
            choice.get_or_insert((i, arg));
        }
        if !matches || (tail.is_some() && choice.is_some()) {
            let Some((start, used)) = choice else {
                return false;
            };
            return match_defaults(
                start..fixed,
                slot,
                tail,
                &args[used..],
                &mut indices[used..],
            );
        }
        indices[arg] = i;
        arg += 1;
    }
    if !accepts_tail(tail, &args[arg..]) {
        return false;
    }
    indices[arg..].fill(fixed);
    true
}

/// For each pair of suffixes, record the earliest argument where the
/// variadic tail can begin. Without a variadic only the empty tail fits.
/// On ties bind an argument to the earliest matching parameter, including
/// when several defaulted parameters have the same label.
fn match_defaults<'a>(
    fixed: Range<usize>,
    slot: impl Fn(usize) -> LabelSlot<'a>,
    tail: Option<LabelSlot<'a>>,
    args: &[Option<impl AsRef<str>>],
    indices: &mut [usize],
) -> bool {
    let limit = fixed.len().min(args.len());
    // Only the next row of split points is needed. Keep one Boolean per
    // parameter/argument pair to reconstruct the preferred mapping.
    let mut ends = vec![usize::MAX; limit + 1];
    let mut take = vec![vec![false; limit]; fixed.len()];
    if limit == args.len() {
        ends[limit] = limit;
    }
    if let Some(tail) = tail {
        // Only the first argument of a variadic can have a label. Locate
        // the last label once instead of scanning every possible suffix.
        let first = args.iter().rposition(Option::is_some).unwrap_or(0);
        for (j, (arg, end)) in args.iter().zip(&mut ends).enumerate().skip(first) {
            if tail.matches(arg) {
                *end = j;
            }
        }
    }
    for (i, row) in take.iter_mut().enumerate().rev() {
        let p = slot(fixed.start + i);
        for j in 0..=i.min(limit) {
            let skip = if p.optional { ends[j] } else { usize::MAX };
            if j < limit && p.matches(&args[j]) && ends[j + 1] <= skip {
                row[j] = true;
                ends[j] = ends[j + 1];
            } else {
                ends[j] = skip;
            }
        }
    }

    let split = ends[0];
    if split == usize::MAX {
        return false;
    }
    let mut j = 0;
    for (i, row) in take.iter().enumerate() {
        if j < split && row[j] {
            indices[j] = fixed.start + i;
            j += 1;
        }
    }
    indices[split..].fill(fixed.end);
    true
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests {
    use std::cell::Cell;

    use super::{LabelSlot, first_label_fault, match_label_slots, overlap_groups, overlaps};

    fn required(label: &str) -> LabelSlot<'_> {
        LabelSlot {
            label: Some(label),
            optional: false,
            variadic: false,
        }
    }

    #[test]
    fn a_fault_skips_defaults_and_never_requires_a_variadic() {
        let default = LabelSlot {
            optional: true,
            ..required("scale")
        };
        let rest = LabelSlot {
            variadic: true,
            ..required("rest")
        };
        let slots = [required("x"), default, required("y"), rest];
        let fault = |labels: &[&str]| {
            let labels: Vec<_> = labels.iter().map(|&label| Some(label)).collect();
            let (fitting, slot) = first_label_fault(&slots, &labels);
            (fitting, slot.and_then(|slot| slot.label))
        };
        assert_eq!(fault(&["x"]), (1, Some("y")));
        assert_eq!(fault(&["x", "z"]), (1, Some("y")));
        assert_eq!(fault(&["z"]), (0, Some("x")));
        assert_eq!(fault(&["x", "scale", "y"]), (3, None));
        assert_eq!(fault(&["x", "y", "rest"]), (3, None));
        assert_eq!(fault(&["x", "y", "z"]), (2, Some("rest")));
        assert_eq!(fault(&["x", "y", "rest", "z"]), (3, None));
    }

    #[test]
    fn omitting_a_trailing_default_only_scans_the_signature_once() {
        let reads = Cell::new(0);
        let mut indices = [usize::MAX; 512];
        let matched = match_label_slots(
            513,
            |i| {
                reads.set(reads.get() + 1);
                LabelSlot {
                    optional: i == 512,
                    ..required("item")
                }
            },
            &[Some("item"); 512],
            &mut indices,
        );
        assert!(matched);
        assert!(indices.iter().copied().eq(0..512));
        // One inspection of the final slot to detect a variadic, then one pass.
        assert!(reads.get() <= 514);
    }

    #[test]
    fn ambiguous_suffix_keeps_absolute_slots_after_a_skipped_default() {
        let params = [
            required("start"),
            LabelSlot {
                optional: true,
                ..required("extra")
            },
            LabelSlot {
                optional: true,
                ..required("item")
            },
            LabelSlot {
                variadic: true,
                ..required("item")
            },
        ];
        for (args, expected) in [
            ([Some("start"), Some("item"), None], [0, 3, 3]),
            ([Some("start"), Some("item"), Some("item")], [0, 2, 3]),
        ] {
            let mut indices = [usize::MAX; 3];
            assert!(match_label_slots(
                params.len(),
                |i| params[i],
                &args,
                &mut indices
            ));
            assert_eq!(indices, expected);
        }
    }

    #[test]
    fn distinct_required_endings_avoid_all_subsets_of_the_prefix() {
        let names: Vec<_> = (0..32).map(|i| format!("item{i}")).collect();
        let signatures: Vec<Vec<_>> = names
            .iter()
            .map(|last| {
                names
                    .iter()
                    .filter(|name| *name != last)
                    .map(|name| LabelSlot {
                        optional: true,
                        ..required(name)
                    })
                    .chain([required(last)])
                    .collect()
            })
            .collect();
        assert!(overlap_groups(&signatures).is_empty());
    }

    #[test]
    fn split_groups_still_report_in_selector_then_declaration_order() {
        let az = vec![required("a"), required("z")];
        let ba = vec![required("b"), required("a")];
        let mut pairs = Vec::new();
        overlaps(
            &[az.clone(), ba.clone(), ba, az.clone(), az],
            |first, current, _| pairs.push((first, current)),
        );
        assert_eq!(pairs, [(0, 3), (0, 4), (1, 2)]);
    }
}
