"use strict";

const { spawn } = require("child_process");
const { EventEmitter } = require("events");
const fs = require("fs");
const os = require("os");
const path = require("path");

/**
 * Maximum single JSON-RPC frame size (64 MiB), matching `finch-lsp`'s transport limit.
 */
const MAX_FRAME_BYTES = 64 * 1024 * 1024;

/**
 * Encodes a JSON-RPC 2.0 object into an LSP `Content-Length`-framed UTF-8 Buffer.
 *
 * Always computes `Content-Length` from UTF-8 byte length (`body.length`),
 * never JavaScript UTF-16 string `.length`.
 *
 * @param {object} payload
 * @returns {Buffer}
 */
function encodeMessage(payload) {
  const body = Buffer.from(JSON.stringify(payload), "utf8");
  const header = Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, "ascii");
  return Buffer.concat([header, body]);
}

/**
 * Incremental LSP `Content-Length` frame decoder over arbitrary Buffer chunks.
 *
 * Safely handles:
 * - Headers or bodies split across arbitrary chunk boundaries (including 1-byte chunks)
 * - Multi-byte UTF-8 sequences split across chunks
 * - Multiple messages coalesced into a single chunk
 * - Additional LSP headers such as `Content-Type`
 * - Stray blank lines between frames
 */
class LspFrameDecoder {
  /**
   * @param {{ onMessage?: (msg: any) => void, onError?: (err: Error) => void, maxFrameBytes?: number }} [options]
   */
  constructor(options = {}) {
    this._buffer = Buffer.alloc(0);
    this._onMessage = typeof options.onMessage === "function" ? options.onMessage : null;
    this._onError = typeof options.onError === "function" ? options.onError : null;
    this._maxFrameBytes =
      typeof options.maxFrameBytes === "number" && options.maxFrameBytes > 0
        ? options.maxFrameBytes
        : MAX_FRAME_BYTES;
  }

  /**
   * Feeds a raw chunk into the decoder and returns all complete JSON-RPC messages decoded.
   *
   * @param {Buffer|Uint8Array|string} chunk
   * @returns {any[]}
   */
  push(chunk) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    if (buf.length === 0) {
      return [];
    }
    this._buffer = this._buffer.length === 0 ? buf : Buffer.concat([this._buffer, buf]);
    const messages = [];

    while (this._buffer.length > 0) {
      // Skip stray CR/LF lines between frames.
      let skip = 0;
      while (skip < this._buffer.length && (this._buffer[skip] === 0x0d || this._buffer[skip] === 0x0a)) {
        skip += 1;
      }
      if (skip > 0) {
        this._buffer = this._buffer.subarray(skip);
        if (this._buffer.length === 0) {
          this._buffer = Buffer.alloc(0);
          break;
        }
      }

      const headerEnd = this._findHeaderTerminator(this._buffer);
      if (!headerEnd) {
        // Wait for more bytes to complete the headers.
        break;
      }

      const headerText = this._buffer.subarray(0, headerEnd.index).toString("ascii");
      const bodyStart = headerEnd.index + headerEnd.separatorLength;
      const contentLength = this._parseContentLength(headerText);

      if (contentLength === null) {
        this._emitError(new Error(`Malformed or missing Content-Length header: ${JSON.stringify(headerText)}`));
        this._buffer = this._buffer.subarray(bodyStart);
        continue;
      }

      if (contentLength > this._maxFrameBytes) {
        this._emitError(
          new Error(`LSP frame length ${contentLength} exceeds max limit ${this._maxFrameBytes}`)
        );
        this._buffer = Buffer.alloc(0);
        break;
      }

      const bodyEnd = bodyStart + contentLength;
      if (this._buffer.length < bodyEnd) {
        // Wait for the rest of the frame body.
        break;
      }

      const bodyBuf = this._buffer.subarray(bodyStart, bodyEnd);
      this._buffer =
        bodyEnd === this._buffer.length ? Buffer.alloc(0) : this._buffer.subarray(bodyEnd);

      try {
        const parsed = JSON.parse(bodyBuf.toString("utf8"));
        messages.push(parsed);
        if (this._onMessage) {
          this._onMessage(parsed);
        }
      } catch (err) {
        this._emitError(new Error(`Invalid JSON-RPC payload: ${err.message}`));
      }
    }

    return messages;
  }

  /**
   * Resets any buffered partial data.
   */
  reset() {
    this._buffer = Buffer.alloc(0);
  }

  /**
   * @param {Buffer} buf
   * @returns {{ index: number, separatorLength: number } | null}
   */
  _findHeaderTerminator(buf) {
    const crlfIdx = buf.indexOf("\r\n\r\n");
    const lfIdx = buf.indexOf("\n\n");
    if (crlfIdx !== -1 && (lfIdx === -1 || crlfIdx < lfIdx)) {
      return { index: crlfIdx, separatorLength: 4 };
    }
    if (lfIdx !== -1) {
      return { index: lfIdx, separatorLength: 2 };
    }
    return null;
  }

  /**
   * @param {string} headerText
   * @returns {number | null}
   */
  _parseContentLength(headerText) {
    const lines = headerText.split(/\r?\n/);
    let length = null;
    for (const rawLine of lines) {
      const line = rawLine.trim();
      if (!line) {
        continue;
      }
      const colonIdx = line.indexOf(":");
      if (colonIdx === -1) {
        return null;
      }
      const name = line.slice(0, colonIdx).trim().toLowerCase();
      const value = line.slice(colonIdx + 1).trim();
      if (name === "content-length") {
        if (!/^\d+$/.test(value)) {
          return null;
        }
        const parsed = Number.parseInt(value, 10);
        if (!Number.isSafeInteger(parsed) || parsed < 0) {
          return null;
        }
        length = parsed;
      }
    }
    return length;
  }

  /**
   * @param {Error} err
   */
  _emitError(err) {
    if (this._onError) {
      this._onError(err);
    }
  }
}

/**
 * Expands a leading `~` or `~/` using `homeDir`.
 *
 * @param {string} rawPath
 * @param {string} homeDir
 * @returns {string}
 */
function expandHome(rawPath, homeDir) {
  if (!rawPath) {
    return "";
  }
  if (rawPath === "~") {
    return homeDir;
  }
  if (rawPath.startsWith("~/") || rawPath.startsWith("~\\")) {
    return path.join(homeDir, rawPath.slice(2));
  }
  return rawPath;
}

/**
 * Checks whether a path exists as an executable regular file (or symlink to one).
 *
 * @param {string} candidate
 * @param {string} [platform]
 * @returns {boolean}
 */
function isExecutableFile(candidate, platform = process.platform) {
  if (!candidate) {
    return false;
  }
  try {
    const stat = fs.statSync(candidate);
    if (!stat.isFile()) {
      return false;
    }
    if (platform === "win32") {
      return true;
    }
    fs.accessSync(candidate, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * Resolves a command name via PATH entries.
 *
 * @param {string} commandName
 * @param {string} pathEnv
 * @param {string} platform
 * @returns {string | null}
 */
function searchInPath(commandName, pathEnv, platform) {
  if (!pathEnv || !commandName) {
    return null;
  }
  const dirs = pathEnv.split(path.delimiter).filter(Boolean);
  for (const dir of dirs) {
    const candidate = path.join(dir, commandName);
    if (isExecutableFile(candidate, platform)) {
      return candidate;
    }
  }
  return null;
}

/**
 * Discovers the `finch-lsp` executable in exact precedence order:
 * 1. `finch.lsp.path` setting (`configuredPath`)
 * 2. `FINCH_LSP_BIN` environment variable
 * 3. `~/.cargo/bin/finch-lsp`
 * 4. `~/.local/bin/finch-lsp`
 * 5. `PATH` lookup
 *
 * @param {{
 *   configuredPath?: string,
 *   env?: NodeJS.ProcessEnv,
 *   homeDir?: string,
 *   platform?: string
 * }} [options]
 * @returns {{ path: string | null, source: string | null, error: string | null }}
 */
function findFinchLspBinary(options = {}) {
  const env = options.env || process.env;
  const homeDir = options.homeDir || os.homedir();
  const platform = options.platform || process.platform;
  const exeName = platform === "win32" ? "finch-lsp.exe" : "finch-lsp";
  const pathEnv = env.PATH || env.Path || "";

  const configured = typeof options.configuredPath === "string" ? options.configuredPath.trim() : "";
  if (configured) {
    const expanded = expandHome(configured, homeDir);
    if (isExecutableFile(expanded, platform)) {
      return { path: expanded, source: "setting", error: null };
    }
    if (!expanded.includes("/") && !expanded.includes("\\")) {
      const fromPath = searchInPath(expanded, pathEnv, platform);
      if (fromPath) {
        return { path: fromPath, source: "setting", error: null };
      }
    }
    return {
      path: null,
      source: "setting",
      error: `Configured finch.lsp.path "${configured}" does not point to an executable file.`
    };
  }

  const envBin = typeof env.FINCH_LSP_BIN === "string" ? env.FINCH_LSP_BIN.trim() : "";
  if (envBin) {
    const expanded = expandHome(envBin, homeDir);
    if (isExecutableFile(expanded, platform)) {
      return { path: expanded, source: "env", error: null };
    }
  }

  const cargoBin = path.join(homeDir, ".cargo", "bin", exeName);
  if (isExecutableFile(cargoBin, platform)) {
    return { path: cargoBin, source: "cargo", error: null };
  }

  const localBin = path.join(homeDir, ".local", "bin", exeName);
  if (isExecutableFile(localBin, platform)) {
    return { path: localBin, source: "local", error: null };
  }

  const pathBin = searchInPath(exeName, pathEnv, platform);
  if (pathBin) {
    return { path: pathBin, source: "path", error: null };
  }

  return { path: null, source: null, error: null };
}

/**
 * Default LSP 3.17 client capabilities advertised by Finch for VS Code.
 */
function defaultClientCapabilities() {
  return {
    workspace: {
      workspaceFolders: true,
      symbol: {
        dynamicRegistration: false
      }
    },
    textDocument: {
      synchronization: {
        dynamicRegistration: false,
        willSave: false,
        willSaveWaitUntil: false,
        didSave: true
      },
      completion: {
        dynamicRegistration: false,
        completionItem: {
          snippetSupport: true,
          documentationFormat: ["markdown", "plaintext"]
        }
      },
      hover: {
        dynamicRegistration: false,
        contentFormat: ["markdown", "plaintext"]
      },
      inlayHint: { dynamicRegistration: false },
      signatureHelp: {
        dynamicRegistration: false,
        signatureInformation: {
          documentationFormat: ["markdown", "plaintext"],
          parameterInformation: {
            labelOffsetSupport: false
          }
        }
      },
      definition: {
        dynamicRegistration: false
      },
      references: {
        dynamicRegistration: false
      },
      documentHighlight: {
        dynamicRegistration: false
      },
      documentSymbol: {
        dynamicRegistration: false,
        hierarchicalDocumentSymbolSupport: true
      },
      publishDiagnostics: {
        relatedInformation: true
      }
    }
  };
}

/**
 * Native zero-dependency JSON-RPC 2.0 / LSP 3.17 stdio client for `finch-lsp`.
 */
class FinchLspClient extends EventEmitter {
  /**
   * @param {{
   *   command: string,
   *   args?: string[],
   *   cwd?: string,
   *   env?: NodeJS.ProcessEnv,
   *   trace?: "off" | "messages" | "verbose",
   *   logger?: (line: string) => void,
   *   requestTimeoutMs?: number
   * }} options
   */
  constructor(options) {
    super();
    if (!options || !options.command) {
      throw new Error("FinchLspClient requires a `command` path.");
    }
    this.command = options.command;
    this.args = Array.isArray(options.args) ? options.args : [];
    this.cwd = options.cwd || undefined;
    this.env = options.env || process.env;
    this.trace = options.trace || "off";
    this.logger = typeof options.logger === "function" ? options.logger : () => {};
    this.requestTimeoutMs =
      typeof options.requestTimeoutMs === "number" && options.requestTimeoutMs > 0
        ? options.requestTimeoutMs
        : 15000;

    this.state = "stopped"; // "stopped" | "starting" | "running" | "stopping"
    this.serverCapabilities = null;
    this.serverInfo = null;

    this._process = null;
    this._nextId = 1;
    this._pending = new Map();
    this._cancelledIds = new Set();
    this._stderrBuffer = "";
    this._decoder = new LspFrameDecoder({
      onMessage: (msg) => this._handleIncomingMessage(msg),
      onError: (err) => {
        this._log(`[transport error] ${err.message}`);
        this.emit("transportError", err);
      }
    });
  }

  /**
   * Updates trace verbosity ("off" | "messages" | "verbose").
   *
   * @param {"off" | "messages" | "verbose"} level
   */
  setTrace(level) {
    if (level === "off" || level === "messages" || level === "verbose") {
      this.trace = level;
    }
  }

  /**
   * @returns {boolean}
   */
  isRunning() {
    return this.state === "running" && this._process !== null && !this._process.killed;
  }

  /**
   * Spawns `finch-lsp`, runs the `initialize` -> `initialized` handshake, and resolves
   * with the server's `InitializeResult`.
   *
   * @param {{
   *   rootUri?: string | null,
   *   rootPath?: string | null,
   *   workspaceFolders?: Array<{ uri: string, name: string }> | null,
   *   capabilities?: object,
   *   clientInfo?: { name: string, version?: string }
   * }} [initOptions]
   * @returns {Promise<any>}
   */
  async start(initOptions = {}) {
    if (this.state !== "stopped") {
      throw new Error(`Cannot start FinchLspClient in state "${this.state}".`);
    }

    this.state = "starting";
    this._decoder.reset();
    this._stderrBuffer = "";
    this._cancelledIds.clear();
    this.serverCapabilities = null;
    this.serverInfo = null;

    this._log(`Starting language server: ${this.command}${this.args.length ? " " + this.args.join(" ") : ""}`);

    const child = spawn(this.command, this.args, {
      cwd: this.cwd,
      env: this.env,
      stdio: ["pipe", "pipe", "pipe"]
    });
    this._process = child;

    const spawnErrorPromise = new Promise((_, reject) => {
      child.once("error", (err) => {
        reject(err);
      });
    });

    child.stdin.on("error", (err) => {
      // EPIPE can occur naturally during shutdown or crash; log without crashing host.
      if (this.state !== "stopping" && this.state !== "stopped") {
        this._log(`[stdin error] ${err.message}`);
      }
    });

    child.stdout.on("data", (chunk) => {
      this._decoder.push(chunk);
    });

    child.stderr.on("data", (chunk) => {
      this._handleStderr(chunk);
    });

    child.on("close", (code, signal) => {
      this._flushStderr();
      const wasExpected = this.state === "stopping" || this.state === "stopped";
      this._process = null;
      this.state = "stopped";
      this._rejectAllPending(
        new Error(`finch-lsp exited (code=${code}, signal=${signal || "none"})`)
      );
      this._log(
        `Language server exited (code=${code}, signal=${signal || "none"}, expected=${wasExpected})`
      );
      this.emit("exit", { code, signal, unexpected: !wasExpected });
    });

    const initializeParams = {
      processId: process.pid,
      clientInfo: initOptions.clientInfo || {
        name: "Finch for VS Code",
        version: "0.1.0"
      },
      rootPath: initOptions.rootPath ?? null,
      rootUri: initOptions.rootUri ?? null,
      workspaceFolders: initOptions.workspaceFolders ?? null,
      capabilities: initOptions.capabilities || defaultClientCapabilities()
    };

    try {
      const result = await Promise.race([
        this.sendRequest("initialize", initializeParams, { allowDuringStart: true }),
        spawnErrorPromise
      ]);

      if (this.state !== "starting") {
        throw new Error("Language server stopped before initialize completed.");
      }

      this.serverCapabilities = (result && result.capabilities) || {};
      this.serverInfo = (result && result.serverInfo) || null;
      this.state = "running";

      this.sendNotification("initialized", {});
      if (this.serverInfo) {
        const ver = this.serverInfo.version ? ` v${this.serverInfo.version}` : "";
        this._log(`Initialized ${this.serverInfo.name}${ver}`);
      } else {
        this._log("Initialized finch-lsp");
      }
      this.emit("ready", result);
      return result;
    } catch (err) {
      this._log(`Failed to initialize finch-lsp: ${err.message}`);
      await this.stop().catch(() => {});
      throw err;
    }
  }

  /**
   * Sends a JSON-RPC 2.0 request and resolves with its `result`.
   *
   * @param {string} method
   * @param {any} params
   * @param {{
   *   cancellationToken?: { isCancellationRequested?: boolean, onCancellationRequested?: (cb: () => void) => { dispose?: () => void } },
   *   timeoutMs?: number,
   *   allowDuringStart?: boolean,
   *   allowDuringStop?: boolean
   * }} [options]
   * @returns {Promise<any>}
   */
  sendRequest(method, params, options = {}) {
    const allowed =
      this.state === "running" ||
      (options.allowDuringStart && this.state === "starting") ||
      (options.allowDuringStop && this.state === "stopping");

    if (!allowed || !this._process || !this._process.stdin || !this._process.stdin.writable) {
      return Promise.reject(new Error(`Cannot send LSP request "${method}" while client is ${this.state}.`));
    }

    const token = options.cancellationToken;
    if (token && token.isCancellationRequested) {
      return Promise.resolve(null);
    }

    const id = this._nextId++;
    const payload = {
      jsonrpc: "2.0",
      id,
      method,
      params: params === undefined ? null : params
    };

    return new Promise((resolve, reject) => {
      const timeoutMs =
        typeof options.timeoutMs === "number" && options.timeoutMs > 0
          ? options.timeoutMs
          : this.requestTimeoutMs;

      let cancelDisposable = null;
      const cleanup = () => {
        clearTimeout(timer);
        if (cancelDisposable && typeof cancelDisposable.dispose === "function") {
          cancelDisposable.dispose();
        }
      };

      const timer = setTimeout(() => {
        if (this._pending.delete(id)) {
          cleanup();
          this._cancelledIds.add(id);
          this._sendRawNotification("$/cancelRequest", { id });
          reject(new Error(`LSP request "${method}" (id=${id}) timed out after ${timeoutMs}ms`));
        }
      }, timeoutMs);
      if (typeof timer.unref === "function") {
        timer.unref();
      }

      if (token && typeof token.onCancellationRequested === "function") {
        cancelDisposable = token.onCancellationRequested(() => {
          if (this._pending.delete(id)) {
            cleanup();
            this._cancelledIds.add(id);
            this._sendRawNotification("$/cancelRequest", { id });
            resolve(null);
          }
        });
      }

      this._pending.set(id, {
        method,
        resolve: (value) => {
          cleanup();
          resolve(value);
        },
        reject: (err) => {
          cleanup();
          reject(err);
        }
      });

      this._writeMessage(payload);
    });
  }

  /**
   * Sends a JSON-RPC 2.0 notification (no response expected).
   *
   * @param {string} method
   * @param {any} params
   */
  sendNotification(method, params) {
    if (this.state !== "running" && this.state !== "stopping") {
      return;
    }
    this._sendRawNotification(method, params);
  }

  /**
   * Cleanly shuts down the language server via LSP `shutdown` -> `exit`.
   *
   * @returns {Promise<void>}
   */
  async stop() {
    if (this.state === "stopped" && !this._process) {
      return;
    }

    const child = this._process;
    const prevState = this.state;
    this.state = "stopping";

    if (child && child.stdin && child.stdin.writable && (prevState === "running" || prevState === "starting")) {
      try {
        await this.sendRequest("shutdown", null, {
          allowDuringStop: true,
          timeoutMs: 2000
        });
      } catch {
        // Ignore shutdown request failures if the server already closed.
      }
      try {
        this._sendRawNotification("exit", null);
      } catch {
        // Ignore write errors during exit.
      }
      try {
        child.stdin.end();
      } catch {
        // Ignore end errors.
      }
    }

    if (child && child.exitCode === null && child.signalCode === null) {
      await new Promise((resolve) => {
        let settled = false;
        let killTimer = null;

        const finish = () => {
          if (settled) {
            return;
          }
          settled = true;
          clearTimeout(termTimer);
          if (killTimer) {
            clearTimeout(killTimer);
          }
          resolve();
        };

        child.once("close", finish);

        const termTimer = setTimeout(() => {
          if (settled) {
            return;
          }
          try {
            child.kill("SIGTERM");
          } catch {
            finish();
            return;
          }
          killTimer = setTimeout(() => {
            if (settled) {
              return;
            }
            try {
              child.kill("SIGKILL");
            } catch {
              // ignore
            }
            finish();
          }, 500);
          if (typeof killTimer.unref === "function") {
            killTimer.unref();
          }
        }, 1500);
        if (typeof termTimer.unref === "function") {
          termTimer.unref();
        }
      });
    }

    this._rejectAllPending(new Error("finch-lsp client stopped"));
    this._process = null;
    this.state = "stopped";
  }

  // -------------------------------------------------------------------------
  // Typed LSP convenience helpers matching `crates/finch-lsp/src/protocol.rs`
  // -------------------------------------------------------------------------

  didOpen(uri, languageId, version, text) {
    this.sendNotification("textDocument/didOpen", {
      textDocument: { uri, languageId, version, text }
    });
  }

  didChange(uri, version, contentChanges) {
    this.sendNotification("textDocument/didChange", {
      textDocument: { uri, version },
      contentChanges
    });
  }

  didSave(uri, text) {
    const params = { textDocument: { uri } };
    if (typeof text === "string") {
      params.text = text;
    }
    this.sendNotification("textDocument/didSave", params);
  }

  didClose(uri) {
    this.sendNotification("textDocument/didClose", {
      textDocument: { uri }
    });
  }

  hover(uri, position, options) {
    return this.sendRequest(
      "textDocument/hover",
      { textDocument: { uri }, position },
      options
    );
  }

  inlayHints(uri, range, options) {
    return this.sendRequest(
      "textDocument/inlayHint",
      { textDocument: { uri }, range },
      options
    );
  }

  definition(uri, position, options) {
    return this.sendRequest(
      "textDocument/definition",
      { textDocument: { uri }, position },
      options
    );
  }

  references(uri, position, includeDeclaration, options) {
    return this.sendRequest(
      "textDocument/references",
      {
        textDocument: { uri },
        position,
        context: { includeDeclaration: Boolean(includeDeclaration) }
      },
      options
    );
  }

  documentHighlight(uri, position, options) {
    return this.sendRequest(
      "textDocument/documentHighlight",
      { textDocument: { uri }, position },
      options
    );
  }

  documentSymbol(uri, options) {
    return this.sendRequest(
      "textDocument/documentSymbol",
      { textDocument: { uri } },
      options
    );
  }

  workspaceSymbol(query, options) {
    return this.sendRequest(
      "workspace/symbol",
      { query: query || "" },
      options
    );
  }

  completion(uri, position, context, options) {
    const params = { textDocument: { uri }, position };
    if (context) {
      params.context = context;
    }
    return this.sendRequest("textDocument/completion", params, options);
  }

  signatureHelp(uri, position, options) {
    return this.sendRequest(
      "textDocument/signatureHelp",
      { textDocument: { uri }, position },
      options
    );
  }

  // -------------------------------------------------------------------------
  // Internal transport & dispatch
  // -------------------------------------------------------------------------

  _sendRawNotification(method, params) {
    if (!this._process || !this._process.stdin || !this._process.stdin.writable) {
      return;
    }
    const payload = {
      jsonrpc: "2.0",
      method,
      params: params === undefined ? null : params
    };
    this._writeMessage(payload);
  }

  _writeMessage(payload) {
    if (!this._process || !this._process.stdin || !this._process.stdin.writable) {
      return;
    }
    this._traceMessage("-->", payload);
    const frame = encodeMessage(payload);
    try {
      this._process.stdin.write(frame);
    } catch (err) {
      this._log(`[write error] ${err.message}`);
    }
  }

  _handleIncomingMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    this._traceMessage("<--", msg);

    const hasId = Object.prototype.hasOwnProperty.call(msg, "id") && msg.id !== null && msg.id !== undefined;
    const hasMethod = typeof msg.method === "string";

    if (hasId && !hasMethod) {
      // Response to a client request.
      if (this._cancelledIds.delete(msg.id)) {
        return;
      }
      const pending = this._pending.get(msg.id);
      if (!pending) {
        return;
      }
      this._pending.delete(msg.id);
      if (msg.error) {
        const err = new Error(msg.error.message || `LSP error ${msg.error.code}`);
        err.code = msg.error.code;
        err.data = msg.error.data;
        pending.reject(err);
      } else {
        pending.resolve(msg.result === undefined ? null : msg.result);
      }
      return;
    }

    if (!hasId && hasMethod) {
      // Server-to-client notification (e.g. textDocument/publishDiagnostics).
      this.emit("notification", msg.method, msg.params);
      this.emit(`notification:${msg.method}`, msg.params);
      return;
    }

    if (hasId && hasMethod) {
      // Server-to-client request: reply cleanly so the server never stalls.
      this._handleServerRequest(msg);
    }
  }

  _handleServerRequest(msg) {
    const id = msg.id;
    switch (msg.method) {
      case "window/workDoneProgress/create":
      case "client/registerCapability":
      case "client/unregisterCapability":
        this._writeMessage({ jsonrpc: "2.0", id, result: null });
        break;
      case "workspace/configuration":
        this._writeMessage({
          jsonrpc: "2.0",
          id,
          result: Array.isArray(msg.params && msg.params.items)
            ? msg.params.items.map(() => null)
            : []
        });
        break;
      default:
        this._writeMessage({
          jsonrpc: "2.0",
          id,
          error: {
            code: -32601,
            message: `Unsupported client request method: ${msg.method}`
          }
        });
        break;
    }
  }

  _rejectAllPending(err) {
    for (const [, pending] of this._pending) {
      pending.reject(err);
    }
    this._pending.clear();
  }

  _handleStderr(chunk) {
    this._stderrBuffer += chunk.toString("utf8");
    const lines = this._stderrBuffer.split(/\r?\n/);
    this._stderrBuffer = lines.pop() || "";
    for (const line of lines) {
      if (line.length > 0) {
        this._log(`[stderr] ${line}`);
      }
    }
  }

  _flushStderr() {
    if (this._stderrBuffer.length > 0) {
      this._log(`[stderr] ${this._stderrBuffer}`);
      this._stderrBuffer = "";
    }
  }

  _traceMessage(direction, msg) {
    if (this.trace === "off") {
      return;
    }
    if (this.trace === "messages") {
      const kind = msg.method
        ? msg.id !== undefined
          ? `request ${msg.method} (id=${msg.id})`
          : `notification ${msg.method}`
        : `response (id=${msg.id}${msg.error ? `, error=${msg.error.code}` : ""})`;
      this._log(`[trace] ${direction} ${kind}`);
      return;
    }
    if (this.trace === "verbose") {
      this._log(`[trace] ${direction} ${JSON.stringify(msg)}`);
    }
  }

  _log(line) {
    try {
      this.logger(line);
    } catch {
      // Never let logger exceptions disrupt transport handling.
    }
  }
}

module.exports = {
  MAX_FRAME_BYTES,
  encodeMessage,
  LspFrameDecoder,
  findFinchLspBinary,
  defaultClientCapabilities,
  FinchLspClient
};
