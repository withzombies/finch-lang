//! Converts `finch_diagnostics::DiagnosticBag` into per-URI LSP
//! `textDocument/publishDiagnostics` notifications, including secondary labels
//! (`relatedInformation`) and clearing stale diagnostics when errors are fixed.

use std::collections::{BTreeMap, HashSet};

use finch_diagnostics::{LabelStyle, Severity};

use crate::analysis::span_to_location;
use crate::position::span_to_range;
use crate::protocol::{
    Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, PublishDiagnosticsParams,
};
use crate::workspace::AnalysisSnapshot;

/// Builds `publishDiagnostics` notifications for every file in `snap` plus any
/// URIs in `previously_published` that no longer appear in `snap` (clearing them).
///
/// Returns `(notifications, current_uris_with_files)` so the caller can update
/// its `published_uris` tracking set.
pub fn build_publish_diagnostics(
    snap: &AnalysisSnapshot,
    previously_published: &HashSet<String>,
) -> (Vec<PublishDiagnosticsParams>, HashSet<String>) {
    let mut by_uri: BTreeMap<String, Vec<Diagnostic>> = BTreeMap::new();

    // Seed files owned by this snapshot with an empty diagnostic list so that
    // fixing all diagnostics in a file publishes `diagnostics: []`.
    if let Some(target_uri) = &snap.standalone_target_uri {
        by_uri.entry(target_uri.clone()).or_default();
    } else {
        for (&fid, uri) in &snap.file_to_uri {
            if !snap.embedded_stdlib_files.contains(&fid) {
                by_uri.entry(uri.clone()).or_default();
            }
        }
    }
    // Also clear any previously published URIs no longer present in the package.
    for old_uri in previously_published {
        by_uri.entry(old_uri.clone()).or_default();
    }

    // Keep compiler diagnostics comparable with batch checking. Editors
    // receive both streams and can filter them independently by source.
    let compiler = snap.diagnostics.diagnostics().iter().map(|d| (d, "finch"));
    let lints = snap
        .lints
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| (d, "finch-lint"));
    for (diag, source) in compiler.chain(lints) {
        let Some(primary_span) = diag.primary_span() else {
            continue;
        };
        if snap.embedded_stdlib_files.contains(&primary_span.file) {
            continue;
        }
        let Some(file) = snap.source_map.get(primary_span.file) else {
            continue;
        };
        let Some(uri) = snap.uri_for_file(primary_span.file) else {
            continue;
        };
        if let Some(target_uri) = &snap.standalone_target_uri
            && uri != target_uri
        {
            continue;
        }

        let range = span_to_range(file, primary_span);
        let lsp_diag = diagnostic_for_span(snap, diag, primary_span, range, source);
        by_uri.entry(uri.to_string()).or_default().push(lsp_diag);
    }

    let mut active_uris = HashSet::new();
    let mut notifications = Vec::with_capacity(by_uri.len());
    for (uri, diagnostics) in by_uri {
        if !diagnostics.is_empty() {
            active_uris.insert(uri.clone());
        }
        notifications.push(PublishDiagnosticsParams {
            uri,
            version: None,
            diagnostics,
        });
    }

    (notifications, active_uris)
}

/// Share warning text and related locations with quick fixes.
pub(super) fn diagnostic_for_span(
    snap: &AnalysisSnapshot,
    diag: &finch_diagnostics::Diagnostic,
    primary_span: finch_diagnostics::Span,
    range: crate::protocol::Range,
    source: &str,
) -> Diagnostic {
    let severity = match diag.severity {
        Severity::Error => DiagnosticSeverity::Error as u8,
        Severity::Warning => DiagnosticSeverity::Warning as u8,
        Severity::Note | Severity::Help => DiagnosticSeverity::Information as u8,
    };

    // Compose rich message combining headline, primary label, notes, and help suggestions.
    let mut message = diag.message.clone();
    if let Some(primary_label) = diag
        .labels
        .iter()
        .find(|l| l.style == LabelStyle::Primary && l.span == primary_span)
        && let Some(lbl_msg) = &primary_label.message
        && !lbl_msg.is_empty()
        && !message.contains(lbl_msg.as_str())
    {
        message.push_str(": ");
        message.push_str(lbl_msg);
    }
    for note in &diag.notes {
        if !note.is_empty() {
            message.push_str("\nnote: ");
            message.push_str(note);
        }
    }
    for suggestion in &diag.suggestions {
        if !suggestion.message.is_empty() {
            message.push_str("\nhelp: ");
            message.push_str(&suggestion.message);
        }
    }

    // Convert secondary labels (and additional primary labels) into `relatedInformation`.
    let mut related = Vec::new();
    for label in &diag.labels {
        if label.span == primary_span && label.style == LabelStyle::Primary {
            continue;
        }
        if let Some(loc) = span_to_location(snap, label.span) {
            let rel_msg = label
                .message
                .clone()
                .unwrap_or_else(|| "related location".to_string());
            related.push(DiagnosticRelatedInformation {
                location: loc,
                message: rel_msg,
            });
        }
    }

    Diagnostic {
        range,
        severity: Some(severity),
        code: diag.code.map(|c| c.as_str().to_string()),
        source: Some(source.to_string()),
        message,
        related_information: if related.is_empty() {
            None
        } else {
            Some(related)
        },
    }
}
