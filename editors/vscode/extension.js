"use strict";

const vscode = require("vscode");
const { FinchLspClient, findFinchLspBinary } = require("./lsp-client");

const DOCUMENT_SELECTOR = [
  { language: "finch", scheme: "file" },
  { language: "finch", scheme: "untitled" }
];

const MAX_CRASH_RESTARTS = 3;
const CRASH_WINDOW_MS = 60 * 1000;
const CRASH_RESTART_DELAY_MS = 1000;

/** @type {FinchExtensionController | null} */
let controller = null;

/**
 * Checks whether a VS Code document should be synchronized with `finch-lsp`.
 *
 * @param {vscode.TextDocument} doc
 * @returns {boolean}
 */
function isFinchDocument(doc) {
  return (
    Boolean(doc) &&
    doc.languageId === "finch" &&
    (doc.uri.scheme === "file" || doc.uri.scheme === "untitled")
  );
}

/**
 * @param {vscode.Position} pos
 */
function toLspPosition(pos) {
  return { line: pos.line, character: pos.character };
}

/**
 * @param {vscode.Range} range
 */
function toLspRange(range) {
  return {
    start: toLspPosition(range.start),
    end: toLspPosition(range.end)
  };
}

/**
 * @param {{ line?: number, character?: number } | null | undefined} pos
 * @returns {vscode.Position}
 */
function toVsCodePosition(pos) {
  const line = pos && typeof pos.line === "number" && pos.line >= 0 ? pos.line : 0;
  const character =
    pos && typeof pos.character === "number" && pos.character >= 0 ? pos.character : 0;
  return new vscode.Position(line, character);
}

/**
 * @param {{ start?: any, end?: any } | null | undefined} range
 * @returns {vscode.Range}
 */
function toVsCodeRange(range) {
  const start = toVsCodePosition(range && range.start);
  const end = toVsCodePosition(range && range.end);
  return end.isBefore(start) ? new vscode.Range(start, start) : new vscode.Range(start, end);
}

/**
 * @param {{ uri: string, range: any } | null | undefined} loc
 * @returns {vscode.Location | null}
 */
function toVsCodeLocation(loc) {
  if (!loc || typeof loc.uri !== "string" || !loc.range) {
    return null;
  }
  return new vscode.Location(vscode.Uri.parse(loc.uri), toVsCodeRange(loc.range));
}

/**
 * Converts LSP 1-based DiagnosticSeverity to VS Code 0-based DiagnosticSeverity.
 *
 * @param {number | undefined} severity
 * @returns {vscode.DiagnosticSeverity}
 */
function toVsCodeSeverity(severity) {
  switch (severity) {
    case 1:
      return vscode.DiagnosticSeverity.Error;
    case 2:
      return vscode.DiagnosticSeverity.Warning;
    case 3:
      return vscode.DiagnosticSeverity.Information;
    case 4:
      return vscode.DiagnosticSeverity.Hint;
    default:
      return vscode.DiagnosticSeverity.Error;
  }
}

/**
 * Converts LSP 1-based DocumentHighlightKind to VS Code 0-based DocumentHighlightKind.
 *
 * @param {number | undefined} kind
 * @returns {vscode.DocumentHighlightKind}
 */
function toVsCodeHighlightKind(kind) {
  switch (kind) {
    case 2:
      return vscode.DocumentHighlightKind.Read;
    case 3:
      return vscode.DocumentHighlightKind.Write;
    case 1:
    default:
      return vscode.DocumentHighlightKind.Text;
  }
}

/**
 * Converts LSP 1-based SymbolKind to VS Code 0-based SymbolKind.
 *
 * @param {number | undefined} kind
 * @returns {vscode.SymbolKind}
 */
function toVsCodeSymbolKind(kind) {
  const table = {
    1: vscode.SymbolKind.File,
    2: vscode.SymbolKind.Module,
    3: vscode.SymbolKind.Namespace,
    4: vscode.SymbolKind.Package,
    5: vscode.SymbolKind.Class,
    6: vscode.SymbolKind.Method,
    7: vscode.SymbolKind.Property,
    8: vscode.SymbolKind.Field,
    9: vscode.SymbolKind.Constructor,
    10: vscode.SymbolKind.Enum,
    11: vscode.SymbolKind.Interface,
    12: vscode.SymbolKind.Function,
    13: vscode.SymbolKind.Variable,
    14: vscode.SymbolKind.Constant,
    15: vscode.SymbolKind.String,
    16: vscode.SymbolKind.Number,
    17: vscode.SymbolKind.Boolean,
    18: vscode.SymbolKind.Array,
    19: vscode.SymbolKind.Object,
    20: vscode.SymbolKind.Key,
    21: vscode.SymbolKind.Null,
    22: vscode.SymbolKind.EnumMember,
    23: vscode.SymbolKind.Struct,
    24: vscode.SymbolKind.Event,
    25: vscode.SymbolKind.Operator,
    26: vscode.SymbolKind.TypeParameter
  };
  return table[kind] !== undefined ? table[kind] : vscode.SymbolKind.Variable;
}

/**
 * Converts LSP 1-based CompletionItemKind to VS Code 0-based CompletionItemKind.
 *
 * @param {number | undefined} kind
 * @returns {vscode.CompletionItemKind | undefined}
 */
function toVsCodeCompletionItemKind(kind) {
  const table = {
    1: vscode.CompletionItemKind.Text,
    2: vscode.CompletionItemKind.Method,
    3: vscode.CompletionItemKind.Function,
    4: vscode.CompletionItemKind.Constructor,
    5: vscode.CompletionItemKind.Field,
    6: vscode.CompletionItemKind.Variable,
    7: vscode.CompletionItemKind.Class,
    8: vscode.CompletionItemKind.Interface,
    9: vscode.CompletionItemKind.Module,
    10: vscode.CompletionItemKind.Property,
    11: vscode.CompletionItemKind.Unit,
    12: vscode.CompletionItemKind.Value,
    13: vscode.CompletionItemKind.Enum,
    14: vscode.CompletionItemKind.Keyword,
    15: vscode.CompletionItemKind.Snippet,
    16: vscode.CompletionItemKind.Color,
    17: vscode.CompletionItemKind.File,
    18: vscode.CompletionItemKind.Reference,
    19: vscode.CompletionItemKind.Folder,
    20: vscode.CompletionItemKind.EnumMember,
    21: vscode.CompletionItemKind.Constant,
    22: vscode.CompletionItemKind.Struct,
    23: vscode.CompletionItemKind.Event,
    24: vscode.CompletionItemKind.Operator,
    25: vscode.CompletionItemKind.TypeParameter
  };
  return table[kind];
}

/**
 * Converts an LSP MarkupContent or string into a VS Code MarkdownString or string.
 *
 * @param {any} markup
 * @returns {vscode.MarkdownString | string | undefined}
 */
function toVsCodeDocumentation(markup) {
  if (!markup) {
    return undefined;
  }
  if (typeof markup === "string") {
    return markup;
  }
  if (typeof markup.value === "string") {
    if (markup.kind === "markdown") {
      const md = new vscode.MarkdownString(markup.value);
      md.isTrusted = false;
      return md;
    }
    return markup.value;
  }
  return undefined;
}

/**
 * Converts an LSP DocumentSymbol tree node to a VS Code DocumentSymbol,
 * ensuring `selectionRange` always stays contained within `range`.
 *
 * @param {any} sym
 * @returns {vscode.DocumentSymbol}
 */
function toVsCodeDocumentSymbol(sym) {
  const range = toVsCodeRange(sym.range);
  let selectionRange = toVsCodeRange(sym.selectionRange || sym.range);
  if (!range.contains(selectionRange)) {
    selectionRange = range;
  }
  const result = new vscode.DocumentSymbol(
    sym.name || "<anonymous>",
    sym.detail || "",
    toVsCodeSymbolKind(sym.kind),
    range,
    selectionRange
  );
  if (Array.isArray(sym.children) && sym.children.length > 0) {
    result.children = sym.children.map(toVsCodeDocumentSymbol);
  }
  return result;
}

/**
 * Converts an LSP CompletionItem to a VS Code CompletionItem.
 *
 * @param {any} item
 * @returns {vscode.CompletionItem}
 */
function toVsCodeCompletionItem(item) {
  const vsItem = new vscode.CompletionItem(
    item.label,
    toVsCodeCompletionItemKind(item.kind)
  );
  if (typeof item.detail === "string") {
    vsItem.detail = item.detail;
  }
  if (item.documentation) {
    vsItem.documentation = toVsCodeDocumentation(item.documentation);
  }
  if (typeof item.sortText === "string") {
    vsItem.sortText = item.sortText;
  }
  if (typeof item.filterText === "string") {
    vsItem.filterText = item.filterText;
  }
  if (typeof item.insertText === "string") {
    // LSP InsertTextFormat: 1 = PlainText, 2 = Snippet
    vsItem.insertText =
      item.insertTextFormat === 2
        ? new vscode.SnippetString(item.insertText)
        : item.insertText;
  }
  return vsItem;
}

/**
 * Manages the `finch-lsp` child process, document synchronization, diagnostics,
 * language providers, status bar indicator, and crash recovery.
 */
class FinchExtensionController {
  /**
   * @param {vscode.ExtensionContext} context
   */
  constructor(context) {
    this.context = context;
    this.output = vscode.window.createOutputChannel("Finch Language Server");
    this.diagnostics = vscode.languages.createDiagnosticCollection("finch");
    this.statusBar = vscode.window.createStatusBarItem(
      vscode.StatusBarAlignment.Right,
      100
    );
    this.statusBar.command = "finch.restartServer";

    /** @type {FinchLspClient | null} */
    this.client = null;
    this._startingPromise = null;
    this._disposed = false;
    this._crashTimestamps = [];
    this._restartTimer = null;

    context.subscriptions.push(this.output, this.diagnostics, this.statusBar);
    this._registerCommands();
    this._registerWorkspaceListeners();
    this._registerLanguageProviders();
  }

  /**
   * Starts the LSP client if enabled and `finch-lsp` is available.
   */
  async start() {
    if (this._disposed) {
      return;
    }
    if (this._startingPromise) {
      return this._startingPromise;
    }

    const config = this._getConfig();
    if (!config.enable) {
      this._log("Finch language server is disabled via `finch.lsp.enable = false`.");
      this._setStatus(
        "$(circle-slash) Finch LSP",
        "Finch Language Server is disabled (finch.lsp.enable = false). Click to check."
      );
      return;
    }

    const discovery = findFinchLspBinary({
      configuredPath: config.path
    });

    if (!discovery.path) {
      if (discovery.error) {
        this._log(discovery.error);
        this._setStatus(
          "$(warning) Finch LSP",
          `${discovery.error} Click to retry.`
        );
      } else {
        this._log(
          "finch-lsp binary not found (searched finch.lsp.path, FINCH_LSP_BIN, ~/.cargo/bin/finch-lsp, ~/.local/bin/finch-lsp, PATH). " +
            "Syntax highlighting and icons remain active; run `./editors/vscode/install.sh` or set `finch.lsp.path` to enable LSP features."
        );
        this._setStatus(
          "$(info) Finch LSP",
          "finch-lsp not installed yet. Run ./editors/vscode/install.sh or set finch.lsp.path, then click to start."
        );
      }
      return;
    }

    this._setStatus(
      "$(sync~spin) Finch LSP",
      `Starting finch-lsp (${discovery.path})...`
    );

    const workspaceFolders = (vscode.workspace.workspaceFolders || []).map((f) => ({
      uri: f.uri.toString(),
      name: f.name
    }));
    const firstFolder = vscode.workspace.workspaceFolders && vscode.workspace.workspaceFolders[0];
    const cwd = firstFolder ? firstFolder.uri.fsPath : undefined;

    const client = new FinchLspClient({
      command: discovery.path,
      cwd,
      trace: config.trace,
      logger: (line) => this._log(line)
    });

    client.on("notification:textDocument/publishDiagnostics", (params) => {
      this._handlePublishDiagnostics(params);
    });

    client.on("exit", ({ code, signal, unexpected }) => {
      if (this.client === client) {
        this.client = null;
      }
      if (this._disposed || !unexpected) {
        return;
      }
      this.diagnostics.clear();
      this._handleUnexpectedExit(code, signal);
    });

    this.client = client;

    this._startingPromise = (async () => {
      try {
        const initResult = await client.start({
          rootUri: firstFolder ? firstFolder.uri.toString() : null,
          rootPath: firstFolder ? firstFolder.uri.fsPath : null,
          workspaceFolders: workspaceFolders.length > 0 ? workspaceFolders : null
        });

        if (this.client !== client || this._disposed) {
          await client.stop().catch(() => {});
          return;
        }

        const versionSuffix =
          initResult && initResult.serverInfo && initResult.serverInfo.version
            ? ` v${initResult.serverInfo.version}`
            : "";
        this._setStatus(
          "$(check) Finch LSP",
          `finch-lsp${versionSuffix} running (${discovery.path}). Click to restart.`
        );

        // Open all currently open Finch documents immediately.
        for (const doc of vscode.workspace.textDocuments) {
          if (isFinchDocument(doc)) {
            client.didOpen(doc.uri.toString(), doc.languageId, doc.version, doc.getText());
          }
        }
        if (client.serverCapabilities.inlayHintProvider) {
          this._registerTypeHints(client);
        }
      } catch (err) {
        if (this.client === client) {
          this.client = null;
        }
        this._log(`Failed to start finch-lsp: ${err.message}`);
        this._setStatus(
          "$(error) Finch LSP",
          `Failed to start finch-lsp: ${err.message}. Click to retry.`
        );
      } finally {
        this._startingPromise = null;
      }
    })();

    return this._startingPromise;
  }

  /**
   * Stops the active LSP client cleanly and clears diagnostics.
   */
  async stop() {
    if (this._restartTimer) {
      clearTimeout(this._restartTimer);
      this._restartTimer = null;
    }
    const client = this.client;
    this.client = null;
    this.diagnostics.clear();
    if (client) {
      await client.stop().catch(() => {});
    }
  }

  /**
   * Restarts the LSP client (bound to `finch.restartServer`).
   */
  async restart() {
    this._crashTimestamps = [];
    this._log("Restarting Finch Language Server...");
    await this.stop();
    await this.start();
  }

  /**
   * Disposes the controller on extension deactivation.
   */
  async dispose() {
    this._disposed = true;
    await this.stop();
  }

  // -------------------------------------------------------------------------
  // Internal helpers
  // -------------------------------------------------------------------------

  _getConfig() {
    const cfg = vscode.workspace.getConfiguration("finch");
    return {
      enable: cfg.get("lsp.enable", true),
      path: cfg.get("lsp.path", ""),
      trace: cfg.get("trace.server", "off")
    };
  }

  _setStatus(text, tooltip) {
    this.statusBar.text = text;
    this.statusBar.tooltip = tooltip;
    this.statusBar.show();
  }

  _log(message) {
    const timestamp = new Date().toISOString();
    this.output.appendLine(`[${timestamp}] ${message}`);
  }

  _handleUnexpectedExit(code, signal) {
    const now = Date.now();
    this._crashTimestamps = this._crashTimestamps.filter((ts) => now - ts < CRASH_WINDOW_MS);
    this._crashTimestamps.push(now);

    if (this._crashTimestamps.length > MAX_CRASH_RESTARTS) {
      this._log(
        `finch-lsp crashed ${this._crashTimestamps.length} times within ${CRASH_WINDOW_MS / 1000}s; auto-restart paused. Run "Finch: Restart Language Server" to restart manually.`
      );
      this._setStatus(
        "$(error) Finch LSP",
        "finch-lsp stopped after repeated crashes. Click to restart."
      );
      return;
    }

    this._log(
      `finch-lsp exited unexpectedly (code=${code}, signal=${signal || "none"}). Restarting in ${CRASH_RESTART_DELAY_MS}ms (attempt ${this._crashTimestamps.length}/${MAX_CRASH_RESTARTS})...`
    );
    this._setStatus(
      "$(sync~spin) Finch LSP",
      "finch-lsp exited unexpectedly; restarting..."
    );

    this._restartTimer = setTimeout(() => {
      this._restartTimer = null;
      this.start().catch(() => {});
    }, CRASH_RESTART_DELAY_MS);
  }

  _handlePublishDiagnostics(params) {
    if (!params || typeof params.uri !== "string" || !Array.isArray(params.diagnostics)) {
      return;
    }

    const uri = vscode.Uri.parse(params.uri);
    const mapped = params.diagnostics.map((d) => {
      const diag = new vscode.Diagnostic(
        toVsCodeRange(d.range),
        typeof d.message === "string" ? d.message : "",
        toVsCodeSeverity(d.severity)
      );
      if (d.code !== undefined && d.code !== null) {
        diag.code = d.code;
      }
      diag.source = typeof d.source === "string" && d.source ? d.source : "finch";

      if (Array.isArray(d.relatedInformation) && d.relatedInformation.length > 0) {
        const related = [];
        for (const info of d.relatedInformation) {
          const loc = toVsCodeLocation(info && info.location);
          if (loc) {
            related.push(
              new vscode.DiagnosticRelatedInformation(
                loc,
                typeof info.message === "string" ? info.message : ""
              )
            );
          }
        }
        if (related.length > 0) {
          diag.relatedInformation = related;
        }
      }
      return diag;
    });

    this.diagnostics.set(uri, mapped);
  }

  _registerCommands() {
    this.context.subscriptions.push(
      vscode.commands.registerCommand("finch.restartServer", () => this.restart())
    );
  }

  _registerWorkspaceListeners() {
    this.context.subscriptions.push(
      vscode.workspace.onDidOpenTextDocument((doc) => {
        if (!isFinchDocument(doc)) {
          return;
        }
        if (this.client && this.client.isRunning()) {
          this.client.didOpen(doc.uri.toString(), doc.languageId, doc.version, doc.getText());
        }
      }),

      vscode.workspace.onDidChangeTextDocument((event) => {
        const doc = event.document;
        if (!isFinchDocument(doc) || event.contentChanges.length === 0) {
          return;
        }
        if (!this.client || !this.client.isRunning()) {
          return;
        }

        const syncOpt = this.client.serverCapabilities && this.client.serverCapabilities.textDocumentSync;
        const syncKind = typeof syncOpt === "number" ? syncOpt : syncOpt && syncOpt.change;

        let changes;
        if (syncKind === 1) {
          // Full document sync
          changes = [{ text: doc.getText() }];
        } else {
          // Incremental sync (finch-lsp default: TextDocumentSyncKind::Incremental = 2)
          changes = event.contentChanges.map((c) => {
            if (c.range) {
              return {
                range: toLspRange(c.range),
                rangeLength: c.rangeLength,
                text: c.text
              };
            }
            return { text: c.text };
          });
        }

        this.client.didChange(doc.uri.toString(), doc.version, changes);
      }),

      vscode.workspace.onDidSaveTextDocument((doc) => {
        if (!isFinchDocument(doc)) {
          return;
        }
        if (this.client && this.client.isRunning()) {
          this.client.didSave(doc.uri.toString(), doc.getText());
        }
      }),

      vscode.workspace.onDidCloseTextDocument((doc) => {
        if (!isFinchDocument(doc)) {
          return;
        }
        if (this.client && this.client.isRunning()) {
          this.client.didClose(doc.uri.toString());
        }
      }),

      vscode.workspace.onDidChangeConfiguration((event) => {
        if (event.affectsConfiguration("finch.trace.server")) {
          if (this.client) {
            this.client.setTrace(this._getConfig().trace);
          }
        }
        if (
          event.affectsConfiguration("finch.lsp.enable") ||
          event.affectsConfiguration("finch.lsp.path")
        ) {
          this.restart().catch(() => {});
        }
      })
    );
  }

  // Register after synchronization so an already open editor can request
  // hints immediately. Restarting the server replaces the provider too.
  _registerTypeHints(client) {
    const provider = vscode.languages.registerInlayHintsProvider(DOCUMENT_SELECTOR, {
      provideInlayHints: async (document, range, token) => {
        if (client !== this.client || !client.isRunning() || token.isCancellationRequested) {
          return [];
        }
        const version = document.version;
        try {
          const hints = await client.inlayHints(
            document.uri.toString(), toLspRange(range), { cancellationToken: token }
          );
          if (token.isCancellationRequested || client !== this.client || document.version !== version) {
            return [];
          }
          return (hints || []).map((hint) => new vscode.InlayHint(
            toVsCodePosition(hint.position), hint.label, vscode.InlayHintKind.Type
          ));
        } catch {
          return [];
        }
      }
    });
    client.once("exit", () => provider.dispose());
  }

  _registerLanguageProviders() {
    // Hover
    this.context.subscriptions.push(
      vscode.languages.registerHoverProvider(DOCUMENT_SELECTOR, {
        provideHover: async (document, position, token) => {
          if (!this.client || !this.client.isRunning()) {
            return null;
          }
          try {
            const res = await this.client.hover(
              document.uri.toString(),
              toLspPosition(position),
              { cancellationToken: token }
            );
            if (!res || !res.contents) {
              return null;
            }
            const contents = toVsCodeDocumentation(res.contents);
            if (!contents) {
              return null;
            }
            const range = res.range ? toVsCodeRange(res.range) : undefined;
            return new vscode.Hover(contents, range);
          } catch {
            return null;
          }
        }
      })
    );

    // Go to Definition
    this.context.subscriptions.push(
      vscode.languages.registerDefinitionProvider(DOCUMENT_SELECTOR, {
        provideDefinition: async (document, position, token) => {
          if (!this.client || !this.client.isRunning()) {
            return null;
          }
          try {
            const res = await this.client.definition(
              document.uri.toString(),
              toLspPosition(position),
              { cancellationToken: token }
            );
            if (!res) {
              return null;
            }
            if (Array.isArray(res)) {
              const locs = res.map(toVsCodeLocation).filter(Boolean);
              return locs.length > 0 ? locs : null;
            }
            return toVsCodeLocation(res);
          } catch {
            return null;
          }
        }
      })
    );

    // Find References
    this.context.subscriptions.push(
      vscode.languages.registerReferenceProvider(DOCUMENT_SELECTOR, {
        provideReferences: async (document, position, context, token) => {
          if (!this.client || !this.client.isRunning()) {
            return [];
          }
          try {
            const res = await this.client.references(
              document.uri.toString(),
              toLspPosition(position),
              Boolean(context && context.includeDeclaration),
              { cancellationToken: token }
            );
            if (!Array.isArray(res)) {
              return [];
            }
            return res.map(toVsCodeLocation).filter(Boolean);
          } catch {
            return [];
          }
        }
      })
    );

    // Document Highlights
    this.context.subscriptions.push(
      vscode.languages.registerDocumentHighlightProvider(DOCUMENT_SELECTOR, {
        provideDocumentHighlights: async (document, position, token) => {
          if (!this.client || !this.client.isRunning()) {
            return [];
          }
          try {
            const res = await this.client.documentHighlight(
              document.uri.toString(),
              toLspPosition(position),
              { cancellationToken: token }
            );
            if (!Array.isArray(res)) {
              return [];
            }
            return res
              .filter((h) => h && h.range)
              .map(
                (h) =>
                  new vscode.DocumentHighlight(
                    toVsCodeRange(h.range),
                    toVsCodeHighlightKind(h.kind)
                  )
              );
          } catch {
            return [];
          }
        }
      })
    );

    // Document Symbols
    this.context.subscriptions.push(
      vscode.languages.registerDocumentSymbolProvider(DOCUMENT_SELECTOR, {
        provideDocumentSymbols: async (document, token) => {
          if (!this.client || !this.client.isRunning()) {
            return [];
          }
          try {
            const res = await this.client.documentSymbol(
              document.uri.toString(),
              { cancellationToken: token }
            );
            if (!Array.isArray(res) || res.length === 0) {
              return [];
            }
            // Distinguish hierarchical DocumentSymbol vs flat SymbolInformation
            if (res[0] && res[0].location) {
              return res
                .map((s) => {
                  const loc = toVsCodeLocation(s.location);
                  if (!loc) {
                    return null;
                  }
                  return new vscode.SymbolInformation(
                    s.name || "<anonymous>",
                    toVsCodeSymbolKind(s.kind),
                    s.containerName || "",
                    loc
                  );
                })
                .filter(Boolean);
            }
            return res.map(toVsCodeDocumentSymbol);
          } catch {
            return [];
          }
        }
      })
    );

    // Workspace Symbols
    this.context.subscriptions.push(
      vscode.languages.registerWorkspaceSymbolProvider({
        provideWorkspaceSymbols: async (query, token) => {
          if (!this.client || !this.client.isRunning()) {
            return [];
          }
          try {
            const res = await this.client.workspaceSymbol(query, {
              cancellationToken: token
            });
            if (!Array.isArray(res)) {
              return [];
            }
            return res
              .map((s) => {
                const loc = toVsCodeLocation(s && s.location);
                if (!loc) {
                  return null;
                }
                return new vscode.SymbolInformation(
                  s.name || "<anonymous>",
                  toVsCodeSymbolKind(s.kind),
                  s.containerName || "",
                  loc
                );
              })
              .filter(Boolean);
          } catch {
            return [];
          }
        }
      })
    );

    // Completions (triggered on `.` and `:`)
    this.context.subscriptions.push(
      vscode.languages.registerCompletionItemProvider(
        DOCUMENT_SELECTOR,
        {
          provideCompletionItems: async (document, position, token, context) => {
            if (!this.client || !this.client.isRunning()) {
              return null;
            }
            try {
              const lspContext = context
                ? {
                    triggerKind: (context.triggerKind ?? 0) + 1,
                    triggerCharacter: context.triggerCharacter
                  }
                : undefined;

              const res = await this.client.completion(
                document.uri.toString(),
                toLspPosition(position),
                lspContext,
                { cancellationToken: token }
              );
              if (!res) {
                return null;
              }
              if (Array.isArray(res)) {
                return res.map(toVsCodeCompletionItem);
              }
              if (Array.isArray(res.items)) {
                return new vscode.CompletionList(
                  res.items.map(toVsCodeCompletionItem),
                  Boolean(res.isIncomplete)
                );
              }
              return null;
            } catch {
              return null;
            }
          }
        },
        ".",
        ":"
      )
    );

    // Signature Help (triggered on `(` and `,`)
    this.context.subscriptions.push(
      vscode.languages.registerSignatureHelpProvider(
        DOCUMENT_SELECTOR,
        {
          provideSignatureHelp: async (document, position, token) => {
            if (!this.client || !this.client.isRunning()) {
              return null;
            }
            try {
              const res = await this.client.signatureHelp(
                document.uri.toString(),
                toLspPosition(position),
                { cancellationToken: token }
              );
              if (!res || !Array.isArray(res.signatures) || res.signatures.length === 0) {
                return null;
              }
              const help = new vscode.SignatureHelp();
              help.activeSignature =
                typeof res.activeSignature === "number" ? res.activeSignature : 0;
              help.activeParameter =
                typeof res.activeParameter === "number" ? res.activeParameter : 0;
              help.signatures = res.signatures.map((sig) => {
                const info = new vscode.SignatureInformation(
                  sig.label || "",
                  toVsCodeDocumentation(sig.documentation)
                );
                if (Array.isArray(sig.parameters)) {
                  info.parameters = sig.parameters.map(
                    (p) =>
                      new vscode.ParameterInformation(
                        p.label,
                        toVsCodeDocumentation(p.documentation)
                      )
                  );
                }
                if (typeof sig.activeParameter === "number") {
                  info.activeParameter = sig.activeParameter;
                }
                return info;
              });
              return help;
            } catch {
              return null;
            }
          }
        },
        "(",
        ","
      )
    );
  }
}

/**
 * Extension activation entry point.
 *
 * @param {vscode.ExtensionContext} context
 */
async function activate(context) {
  controller = new FinchExtensionController(context);
  await controller.start();
}

/**
 * Extension deactivation entry point.
 */
async function deactivate() {
  if (controller) {
    const active = controller;
    controller = null;
    await active.dispose();
  }
}

module.exports = {
  activate,
  deactivate
};
