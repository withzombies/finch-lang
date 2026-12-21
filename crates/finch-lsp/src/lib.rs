//! Finch Language Server Protocol (LSP) server library.
//!
//! 100% panic-free LSP 3.17 implementation backed directly by `finch-syntax`,
//! `finch-sema`, `finch-diagnostics`, and `finch-bindgen`.

pub mod analysis;
#[cfg(any(kani, test))]
mod contracts;
#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;
pub mod position;
pub mod protocol;
pub mod transport;
pub mod workspace;

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::analysis::{actions, completion, diagnostics, goto, hover, inlay, signature, symbols};
use crate::position::file_uri_to_path;
use crate::protocol::{
    CodeActionParams, CompletionParams, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentSymbolParams, IncomingMessage,
    InitializeParams, InitializeResult, InlayHintParams, NotificationMessage, OutgoingNotification,
    PublishDiagnosticsParams, ReferenceParams, RequestMessage, ResponseMessage, ServerCapabilities,
    ServerInfo, SignatureHelpParams, TextDocumentPositionParams, WorkspaceSymbolParams,
    error_codes,
};
use crate::transport::{TransportError, read_message, write_notification, write_response};
use crate::workspace::Workspace;

/// Server name advertised in `initialize`.
pub const SERVER_NAME: &str = "finch-lsp";

/// Server version advertised in `initialize` and `--version`.
pub const SERVER_VERSION: &str = finch_abi::TOOLCHAIN_VERSION;

/// Exit status returned by [`Server::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// Clean exit after `shutdown` -> `exit` (or clean EOF).
    Clean,
    /// `exit` notification received without a prior `shutdown` request (LSP exit code 1).
    ExitBeforeShutdown,
}

impl ExitStatus {
    /// Converts the status into a POSIX process exit code.
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::ExitBeforeShutdown => 1,
        }
    }
}

/// Stateful Finch LSP server handling JSON-RPC 2.0 requests and notifications.
pub struct Server {
    workspace: Workspace,
    initialized: bool,
    document_changes: bool,
    shutdown_requested: bool,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    /// Creates a new uninitialized Finch LSP server.
    pub fn new() -> Self {
        Self {
            workspace: Workspace::new(),
            initialized: false,
            document_changes: false,
            shutdown_requested: false,
        }
    }

    /// Runs the JSON-RPC event loop over `reader` and `writer` until `exit` or EOF.
    pub fn run<R: BufRead, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> ExitStatus {
        loop {
            let msg = match read_message(reader) {
                Ok(Some(m)) => m,
                Ok(None) => return ExitStatus::Clean,
                Err(TransportError::Io(_)) => return ExitStatus::Clean,
                Err(TransportError::InvalidJson(err)) => {
                    let resp = ResponseMessage::err(
                        None,
                        error_codes::PARSE_ERROR,
                        format!("JSON parse error: {err}"),
                    );
                    let _ = write_response(writer, &resp);
                    continue;
                }
                Err(err) => {
                    let resp =
                        ResponseMessage::err(None, error_codes::INVALID_REQUEST, err.to_string());
                    let _ = write_response(writer, &resp);
                    continue;
                }
            };

            match msg {
                IncomingMessage::Request(req) => {
                    let resp = self.handle_request(req);
                    if write_response(writer, &resp).is_err() {
                        return ExitStatus::Clean;
                    }
                }
                IncomingMessage::Notification(notif) => {
                    if notif.method == "exit" {
                        return if self.shutdown_requested {
                            ExitStatus::Clean
                        } else {
                            ExitStatus::ExitBeforeShutdown
                        };
                    }
                    let outgoing = self.handle_notification(notif);
                    for out_notif in outgoing {
                        if write_notification(writer, &out_notif).is_err() {
                            return ExitStatus::Clean;
                        }
                    }
                }
                IncomingMessage::Response => {}
            }
        }
    }

    /// Dispatches a single JSON-RPC request and produces its [`ResponseMessage`].
    pub fn handle_request(&mut self, req: RequestMessage) -> ResponseMessage {
        let id = req.id;

        if req.method == "initialize" {
            let params: InitializeParams = match parse_params(req.params) {
                Ok(p) => p,
                Err(msg) => {
                    return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                }
            };
            self.initialized = true;
            self.document_changes = params
                .capabilities
                .pointer("/workspace/workspaceEdit/documentChanges")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            self.workspace.lint_config.extended = params
                .initialization_options
                .pointer("/lint/extended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let roots = extract_workspace_roots(&params);
            self.workspace.set_workspace_roots(roots);

            let result = InitializeResult {
                capabilities: ServerCapabilities::finch_default(),
                server_info: Some(ServerInfo {
                    name: SERVER_NAME.to_string(),
                    version: Some(SERVER_VERSION.to_string()),
                }),
            };
            return serialize_ok(id, &result);
        }

        if !self.initialized {
            return ResponseMessage::err(
                Some(id),
                error_codes::SERVER_NOT_INITIALIZED,
                "server has not been initialized",
            );
        }

        if req.method == "shutdown" {
            self.shutdown_requested = true;
            return ResponseMessage::ok(id, Value::Null);
        }

        if self.shutdown_requested {
            return ResponseMessage::err(
                Some(id),
                error_codes::INVALID_REQUEST,
                "server is shutting down",
            );
        }

        match req.method.as_str() {
            "textDocument/codeAction" => {
                let params: CodeActionParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let actions =
                    actions::quick_fixes(&mut self.workspace, &params, self.document_changes);
                serialize_ok(id, &actions)
            }
            "textDocument/inlayHint" => {
                let params: InlayHintParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let uri = &params.text_document.uri;
                let hints = self
                    .workspace
                    .snapshot_for_uri(uri)
                    .map(|snap| inlay::type_hints(&snap, uri, params.range))
                    .unwrap_or_default();
                serialize_ok(id, &hints)
            }
            "textDocument/hover" => {
                let params: TextDocumentPositionParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = self
                    .workspace
                    .snapshot_for_uri(&params.text_document.uri)
                    .and_then(|snap| {
                        hover::hover_at(&snap, &params.text_document.uri, params.position)
                    });
                serialize_ok(id, &result)
            }
            "textDocument/definition" => {
                let params: TextDocumentPositionParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = self
                    .workspace
                    .snapshot_for_uri(&params.text_document.uri)
                    .and_then(|snap| {
                        goto::goto_definition(&snap, &params.text_document.uri, params.position)
                    });
                serialize_ok(id, &result)
            }
            "textDocument/references" => {
                let params: ReferenceParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = self.workspace.references(
                    &params.text_document.uri,
                    params.position,
                    params.context.include_declaration,
                );
                serialize_ok(id, &result)
            }
            "textDocument/documentHighlight" => {
                let params: TextDocumentPositionParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = self
                    .workspace
                    .snapshot_for_uri(&params.text_document.uri)
                    .map(|snap| {
                        goto::document_highlights(&snap, &params.text_document.uri, params.position)
                    })
                    .unwrap_or_default();
                serialize_ok(id, &result)
            }
            "textDocument/documentSymbol" => {
                let params: DocumentSymbolParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = self
                    .workspace
                    .snapshot_for_uri(&params.text_document.uri)
                    .map(|snap| symbols::document_symbols(&snap, &params.text_document.uri))
                    .unwrap_or_default();
                serialize_ok(id, &result)
            }
            "workspace/symbol" => {
                let params: WorkspaceSymbolParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let snaps = self.workspace.all_snapshots();
                let result = symbols::workspace_symbols(&snaps, &params.query);
                serialize_ok(id, &result)
            }
            "textDocument/completion" => {
                let params: CompletionParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = completion::complete_at(
                    &mut self.workspace,
                    &params.text_document.uri,
                    params.position,
                );
                serialize_ok(id, &result)
            }
            "textDocument/signatureHelp" => {
                let params: SignatureHelpParams = match parse_params(req.params) {
                    Ok(p) => p,
                    Err(msg) => {
                        return ResponseMessage::err(Some(id), error_codes::INVALID_PARAMS, msg);
                    }
                };
                let result = signature::signature_help_at(
                    &mut self.workspace,
                    &params.text_document.uri,
                    params.position,
                );
                serialize_ok(id, &result)
            }
            other => ResponseMessage::err(
                Some(id),
                error_codes::METHOD_NOT_FOUND,
                format!("unsupported LSP method `{other}`"),
            ),
        }
    }

    /// Dispatches a JSON-RPC notification and returns any outgoing notifications
    /// (such as `textDocument/publishDiagnostics`).
    pub fn handle_notification(&mut self, notif: NotificationMessage) -> Vec<OutgoingNotification> {
        match notif.method.as_str() {
            "initialized" | "$/cancelRequest" | "$/setTrace" => Vec::new(),
            "textDocument/didOpen" => {
                let Ok(params) = parse_params::<DidOpenTextDocumentParams>(notif.params) else {
                    return Vec::new();
                };
                let uri = params.text_document.uri;
                let (snap, prev_uris) = self.workspace.did_open(
                    uri.clone(),
                    params.text_document.version,
                    params.text_document.text,
                );
                self.publish_diagnostics_for_snapshot(&uri, &snap, &prev_uris)
            }
            "textDocument/didChange" => {
                let Ok(params) = parse_params::<DidChangeTextDocumentParams>(notif.params) else {
                    return Vec::new();
                };
                let uri = params.text_document.uri;
                let Some((snap, prev_uris)) = self.workspace.did_change(
                    &uri,
                    params.text_document.version,
                    &params.content_changes,
                ) else {
                    return Vec::new();
                };
                self.publish_diagnostics_for_snapshot(&uri, &snap, &prev_uris)
            }
            "textDocument/didSave" => {
                let Ok(params) = parse_params::<DidSaveTextDocumentParams>(notif.params) else {
                    return Vec::new();
                };
                let uri = params.text_document.uri;
                let (snap, prev_uris) = self.workspace.did_save(&uri, params.text);
                self.publish_diagnostics_for_snapshot(&uri, &snap, &prev_uris)
            }
            "textDocument/didClose" => {
                let Ok(params) = parse_params::<DidCloseTextDocumentParams>(notif.params) else {
                    return Vec::new();
                };
                let uri = params.text_document.uri;
                let (maybe_snap, prev_uris) = self.workspace.did_close(&uri);
                if let Some(snap) = maybe_snap {
                    self.publish_diagnostics_for_snapshot(&uri, &snap, &prev_uris)
                } else {
                    prev_uris
                        .into_iter()
                        .filter_map(|cleared_uri| {
                            let payload = PublishDiagnosticsParams {
                                uri: cleared_uri,
                                version: None,
                                diagnostics: Vec::new(),
                            };
                            serde_json::to_value(payload).ok().map(|v| {
                                OutgoingNotification::new("textDocument/publishDiagnostics", v)
                            })
                        })
                        .collect()
                }
            }
            _ => Vec::new(),
        }
    }

    fn publish_diagnostics_for_snapshot(
        &mut self,
        trigger_uri: &str,
        snap: &workspace::AnalysisSnapshot,
        prev_uris: &HashSet<String>,
    ) -> Vec<OutgoingNotification> {
        let (notifications, active_uris) = diagnostics::build_publish_diagnostics(snap, prev_uris);
        self.workspace
            .record_published_uris(trigger_uri, active_uris);
        notifications
            .into_iter()
            .filter_map(|p| {
                serde_json::to_value(p)
                    .ok()
                    .map(|v| OutgoingNotification::new("textDocument/publishDiagnostics", v))
            })
            .collect()
    }
}

fn parse_params<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|err| format!("invalid params: {err}"))
}

fn serialize_ok<T: serde::Serialize>(id: protocol::RequestId, value: &T) -> ResponseMessage {
    match serde_json::to_value(value) {
        Ok(json) => ResponseMessage::ok(id, json),
        Err(err) => ResponseMessage::err(
            Some(id),
            error_codes::INTERNAL_ERROR,
            format!("response serialization failed: {err}"),
        ),
    }
}

fn extract_workspace_roots(params: &InitializeParams) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(folders) = &params.workspace_folders {
        for folder in folders {
            if let Some(p) = file_uri_to_path(&folder.uri) {
                roots.push(p);
            }
        }
    }
    if roots.is_empty() {
        if let Some(root_uri) = &params.root_uri {
            if let Some(p) = file_uri_to_path(root_uri) {
                roots.push(p);
            }
        } else if let Some(root_path) = &params.root_path {
            roots.push(PathBuf::from(root_path));
        }
    }
    roots
}
