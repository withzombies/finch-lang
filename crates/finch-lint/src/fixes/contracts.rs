//! The edit planner applies a sorted batch to a single immutable snapshot.
use super::{EditAction, classify_edit};

// A skipped span touches no text. An applied span must leave three usable
// slices, including the prefix since the previous replacement and the tail.
pub(super) fn valid_decision(
    text: &str,
    cursor: usize,
    start: usize,
    end: usize,
    action: EditAction,
) -> bool {
    let pieces = text.get(cursor..start).is_some()
        && text.get(start..end).is_some()
        && text.get(end..).is_some();
    match action {
        EditAction::SkipOverlap => start < cursor,
        EditAction::Apply => pieces,
        EditAction::Invalid => start >= cursor && !pieces,
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::fixes::classify_edit))]
#[cfg_attr(not(kani), test)]
fn proof_edit_span_contract() {
    let texts = ["", "abc", "a水z", "a🦀z"];
    #[cfg(kani)]
    {
        let source = texts[usize::from(kani::any::<u8>()) % texts.len()];
        let cursor: usize = kani::any();
        let start: usize = kani::any();
        let end: usize = kani::any();
        let action = classify_edit(source, cursor, start, end);
        kani::cover!(
            action == EditAction::Apply && cursor == 1 && start == 1 && end == 5,
            "adjacent edit"
        );
        kani::cover!(
            action == EditAction::SkipOverlap && start < cursor,
            "overlap"
        );
        kani::cover!(action == EditAction::Invalid && end < start, "reversed");
        kani::cover!(
            action == EditAction::Invalid && end == usize::MAX,
            "far past end"
        );
        kani::cover!(
            action == EditAction::Invalid
                && cursor == 2
                && start == 5
                && end == 6
                && source.len() == 6,
            "split cursor"
        );
    }
    #[cfg(not(kani))]
    for source in texts {
        for cursor in 0..=source.len() + 1 {
            for start in 0..=source.len() + 1 {
                for end in 0..=source.len() + 1 {
                    assert!(valid_decision(
                        source,
                        cursor,
                        start,
                        end,
                        classify_edit(source, cursor, start, end)
                    ));
                }
            }
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(not(kani), test)]
fn proof_following_edit_preserves_unicode() {
    #[cfg(kani)]
    check_after_prefix(kani::any(), kani::any());
    #[cfg(not(kani))]
    for start in [0, 1, 2, 3, 4, 5, 6, 7, usize::MAX] {
        for end in [0, 1, 2, 3, 4, 5, 6, 7, usize::MAX] {
            check_after_prefix(start, end);
        }
    }
}

fn check_after_prefix(start: usize, end: usize) {
    // The preceding edit consumed byte zero. The crab occupies bytes 1..5.
    let text = "a🦀z";
    let decision = classify_edit(text, 1, start, end);
    let expected = match (start, end) {
        (0, _) => EditAction::SkipOverlap,
        (1, 1 | 5 | 6) | (5, 5 | 6) | (6, 6) => EditAction::Apply,
        _ => EditAction::Invalid,
    };
    assert!(decision == expected, "wrong rewrite boundary");
    if decision == EditAction::Apply {
        let prefix = &text[1..start];
        let tail = &text[end..];
        assert!(prefix.len() + (end - start) + tail.len() == text.len() - 1);
    }
    #[cfg(kani)]
    {
        kani::cover!(
            start == 1 && end == 5 && decision == EditAction::Apply,
            "replace whole scalar"
        );
        kani::cover!(
            start == 1 && end == 2 && decision == EditAction::Invalid,
            "split scalar"
        );
        kani::cover!(
            start == 0 && end == 6 && decision == EditAction::SkipOverlap,
            "skip outer edit"
        );
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn adjacent_fixes_and_rejected_partial_scalars() {
    use super::{FixPlan, LintCode, LintFix, Span};
    use finch_diagnostics::FileId;
    let edit = |start, end, value: &str| {
        let span = Span::from_offsets(FileId::DUMMY, start, end);
        LintFix {
            code: LintCode::L0001,
            primary: span,
            span,
            replacement: value.into(),
        }
    };
    let mut plan = FixPlan::default();
    let changes = vec![edit(1, 4, "b"), edit(0, 1, "a"), edit(0, 8, "outer")];
    assert!(plan.rewrite("ok".into(), "xＢ🦀".into(), changes).is_ok());
    assert_eq!(plan.count, 2);
    assert_eq!(
        plan.files.get("ok").map(|entry| entry.edited.as_str()),
        Some("ab🦀")
    );
    assert!(
        plan.rewrite("bad".into(), "xＢ🦀".into(), vec![edit(1, 3, "partial")])
            .is_err()
    );
    assert!(!plan.files.contains_key("bad"));
}
