//! Offer lint edits and safe repairs for the current document revision. The editor owns
//! version checks, applying edits, undo and saving the document.

use finch_diagnostics::TextEdit;
use finch_lint::LintCode;
use serde_json::{Value, json};

use crate::position::span_to_range;
use crate::protocol::{CodeActionParams, Range};
use crate::workspace::Workspace;

use super::diagnostics::diagnostic_for_span;

pub fn quick_fixes(
    workspace: &mut Workspace,
    params: &CodeActionParams,
    document_changes: bool,
) -> Vec<Value> {
    if params
        .context
        .only
        .as_ref()
        .is_some_and(|kinds| !kinds.iter().any(|k| k == "quickfix" || k.is_empty()))
    {
        return Vec::new();
    }

    let uri = &params.text_document.uri;
    let Some(snap) = workspace.snapshot_for_uri(uri) else {
        return Vec::new();
    };
    let Some(doc) = workspace.open_doc(uri) else {
        return Vec::new();
    };
    let Some(file) = snap
        .file_id_for_uri(uri)
        .and_then(|id| snap.source_map.get(id))
    else {
        return Vec::new();
    };
    if file.source() != doc.text {
        return Vec::new();
    }
    let action = |title: String, diagnostic: Value, edits: Vec<Value>| {
        let edit = if document_changes {
            json!({"documentChanges": [{
                "textDocument": {"uri": uri, "version": doc.version},
                "edits": edits,
            }]})
        } else {
            json!({"changes": {(uri): edits}})
        };
        json!({
            "title": title,
            "kind": "quickfix",
            "diagnostics": [diagnostic],
            "edit": edit,
        })
    };
    let change = |span, text: &str| json!({"range": span_to_range(file, span), "newText": text});

    let mut actions = Vec::new();
    // The rules wait until the errors are gone. Offer the repairs of errors.
    let errors = snap.diagnostics.diagnostics().iter();
    let errors = errors.filter(|d| d.is_error()).map(|d| (d, None));
    let lints = snap.lints.diagnostics.diagnostics().iter();
    let lints = lints.map(|d| (d, d.code.and_then(|code| LintCode::parse(code.as_str()))));
    for (diagnostic, lint) in errors.chain(lints) {
        // A standalone file may supply an import to an unchecked sibling.
        if lint == Some(LintCode::L0015) && snap.standalone_target_uri.is_some() {
            continue;
        }
        let (Some(edits), Some(primary)) = (diagnostic.safe_edits(), diagnostic.primary_span())
        else {
            continue;
        };
        if primary.file != file.id() || edits.iter().any(|edit| edit.span.file != file.id()) {
            continue;
        }
        // The squiggle and the edit can be different. For example, the
        // diagnostic points at the binding and the edit replaces `var`.
        let range = span_to_range(file, primary);
        if !intersects(params.range, range) {
            continue;
        }
        let (title, source) = match lint {
            Some(code) => {
                let summary = code.summary().trim_end_matches('.');
                (format!("{summary} ({code})"), "finch-lint")
            }
            None => (repair_title(file.source(), edits), "finch"),
        };
        actions.push(action(
            title,
            json!(diagnostic_for_span(
                &snap, diagnostic, primary, range, source
            )),
            edits.iter().map(|e| change(e.span, &e.text)).collect(),
        ));
    }
    actions
}

/// Show a short result, as in "Write `.some(n)`".
fn repair_title(source: &str, edits: &[TextEdit]) -> String {
    let mut text = String::new();
    let mut at = None;
    for edit in edits {
        let range = edit.span.range();
        if let Some(at) = at {
            text.push_str(source.get(at..range.start).unwrap_or_default());
        }
        text.push_str(&edit.text);
        at = Some(range.end);
    }
    if text.len() <= 48 && !text.contains('\n') {
        format!("Write `{text}`")
    } else {
        let first = edits.first().map_or("", |edit| edit.text.as_str());
        let last = edits.last().map_or("", |edit| edit.text.as_str());
        format!("Write `{first}...{last}`")
    }
}

fn intersects(selection: Range, warning: Range) -> bool {
    if selection.start == selection.end {
        warning.start <= selection.start && selection.start <= warning.end
    } else {
        selection.start < selection.end
            && warning.start < selection.end
            && selection.start < warning.end
    }
}
