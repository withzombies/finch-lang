//! Offer lint edits for the current document revision. The editor owns
//! version checks, applying edits, undo and saving the document.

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
    if file.source() != doc.text || snap.diagnostics.has_errors() {
        return Vec::new();
    }

    let mut actions = Vec::new();
    for fix in snap
        .lints
        .fixes
        .iter()
        .filter(|fix| fix.primary.file == file.id())
    {
        // The squiggle and the edit can be different. For example, the
        // diagnostic points at the binding and the edit replaces `var`.
        let range = span_to_range(file, fix.primary);
        if !intersects(params.range, range) {
            continue;
        }
        let Some(diagnostic) = snap.lints.diagnostics.diagnostics().iter().find(|d| {
            d.code.is_some_and(|code| code.as_str() == fix.code.code())
                && d.primary_span() == Some(fix.primary)
        }) else {
            continue;
        };
        let change = json!({
            "range": span_to_range(file, fix.span),
            "newText": fix.replacement,
        });
        let edit = if document_changes {
            json!({"documentChanges": [{
                "textDocument": {"uri": uri, "version": doc.version},
                "edits": [change],
            }]})
        } else {
            json!({"changes": {(uri): [change]}})
        };
        actions.push(json!({
            "title": format!("{} ({})", fix.code.summary().trim_end_matches('.'), fix.code),
            "kind": "quickfix",
            "diagnostics": [diagnostic_for_span(&snap, diagnostic, fix.primary, range, "finch-lint")],
            "edit": edit,
        }));
    }
    actions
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
