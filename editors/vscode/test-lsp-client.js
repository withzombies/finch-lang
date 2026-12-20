"use strict";

const assert = require("assert");
const fs = require("fs");
const os = require("os");
const path = require("path");
const { pathToFileURL } = require("url");

const {
  encodeMessage,
  LspFrameDecoder,
  findFinchLspBinary,
  FinchLspClient
} = require("./lsp-client");

async function testFramingAndUtf8() {
  const sampleMessages = [
    {
      jsonrpc: "2.0",
      id: 1,
      method: "textDocument/didOpen",
      params: {
        textDocument: {
          uri: "file:///tmp/utf8.finch",
          languageId: "finch",
          version: 1,
          text: 'let bird = "🐦 finch 👨‍👩‍👧‍👦 日本語 café"\n'
        }
      }
    },
    {
      jsonrpc: "2.0",
      method: "textDocument/publishDiagnostics",
      params: {
        uri: "file:///tmp/utf8.finch",
        diagnostics: [
          {
            range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } },
            severity: 1,
            message: "emoji 🦀 and grapheme e\u0301 test"
          }
        ]
      }
    }
  ];

  // Verify Content-Length uses UTF-8 byte length, strictly greater than JS string length for multi-byte chars.
  const jsonStr = JSON.stringify(sampleMessages[0]);
  const utf8Len = Buffer.byteLength(jsonStr, "utf8");
  assert.ok(utf8Len > jsonStr.length, "Expected multi-byte UTF-8 payload to exceed JS UTF-16 length");

  const frame0 = encodeMessage(sampleMessages[0]);
  const headerPrefix = frame0.subarray(0, frame0.indexOf("\r\n\r\n")).toString("ascii");
  assert.strictEqual(headerPrefix, `Content-Length: ${utf8Len}`);

  const frame1 = encodeMessage(sampleMessages[1]);
  const combined = Buffer.concat([
    Buffer.from("\r\n", "ascii"), // stray blank line
    frame0,
    Buffer.from("Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n", "ascii"),
    frame1
  ]);

  // 1) Feed 1 byte at a time (splits headers, CRLFCRLF, and multi-byte UTF-8 sequences).
  {
    const received = [];
    const decoder = new LspFrameDecoder({ onMessage: (m) => received.push(m) });
    for (let i = 0; i < combined.length; i += 1) {
      decoder.push(combined.subarray(i, i + 1));
    }
    assert.deepStrictEqual(received, sampleMessages);
  }

  // 2) Feed entire coalesced buffer in one chunk.
  {
    const decoder = new LspFrameDecoder();
    const received = decoder.push(combined);
    assert.deepStrictEqual(received, sampleMessages);
  }

  // 3) Feed odd-sized chunks (7 bytes at a time).
  {
    const received = [];
    const decoder = new LspFrameDecoder({ onMessage: (m) => received.push(m) });
    for (let i = 0; i < combined.length; i += 7) {
      decoder.push(combined.subarray(i, i + 7));
    }
    assert.deepStrictEqual(received, sampleMessages);
  }

  // 4) Malformed header triggers onError without crashing and recovers for subsequent frames.
  {
    const errors = [];
    const received = [];
    const decoder = new LspFrameDecoder({
      onMessage: (m) => received.push(m),
      onError: (err) => errors.push(err)
    });
    decoder.push(Buffer.concat([Buffer.from("Bad-Header-No-Length: 1\r\n\r\n", "ascii"), frame1]));
    assert.strictEqual(errors.length, 1);
    assert.deepStrictEqual(received, [sampleMessages[1]]);
  }

  console.log("PASS: Content-Length framing, split chunks, and multi-byte UTF-8");
}

function makeFakeExe(filePath) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
}

function testBinaryDiscovery() {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "finch-vscode-discovery-"));
  try {
    const fakeHome = path.join(tmpRoot, "home");
    const customBin = path.join(tmpRoot, "custom", "finch-lsp");
    const envBin = path.join(tmpRoot, "env", "finch-lsp");
    const cargoBin = path.join(fakeHome, ".cargo", "bin", "finch-lsp");
    const localBin = path.join(fakeHome, ".local", "bin", "finch-lsp");
    const pathDir = path.join(tmpRoot, "pathdir");
    const pathBin = path.join(pathDir, "finch-lsp");

    makeFakeExe(customBin);
    makeFakeExe(envBin);
    makeFakeExe(cargoBin);
    makeFakeExe(localBin);
    makeFakeExe(pathBin);

    // 1. Configured setting wins over everything.
    let res = findFinchLspBinary({
      configuredPath: customBin,
      env: { FINCH_LSP_BIN: envBin, PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, customBin);
    assert.strictEqual(res.source, "setting");

    // 2. FINCH_LSP_BIN wins over ~/.cargo/bin, ~/.local/bin, PATH.
    res = findFinchLspBinary({
      configuredPath: "",
      env: { FINCH_LSP_BIN: envBin, PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, envBin);
    assert.strictEqual(res.source, "env");

    // 3. ~/.cargo/bin/finch-lsp wins over ~/.local/bin and PATH.
    res = findFinchLspBinary({
      configuredPath: "",
      env: { PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, cargoBin);
    assert.strictEqual(res.source, "cargo");

    // 4. ~/.local/bin/finch-lsp wins over PATH when ~/.cargo/bin missing.
    fs.unlinkSync(cargoBin);
    res = findFinchLspBinary({
      configuredPath: "",
      env: { PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, localBin);
    assert.strictEqual(res.source, "local");

    // 5. PATH fallback when home bins missing.
    fs.unlinkSync(localBin);
    res = findFinchLspBinary({
      configuredPath: "",
      env: { PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, pathBin);
    assert.strictEqual(res.source, "path");

    // 6. Missing binary returns null without error.
    fs.unlinkSync(pathBin);
    res = findFinchLspBinary({
      configuredPath: "",
      env: { PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, null);
    assert.strictEqual(res.error, null);

    // 7. Explicit missing finch.lsp.path reports clear error.
    res = findFinchLspBinary({
      configuredPath: path.join(tmpRoot, "does-not-exist"),
      env: { PATH: pathDir },
      homeDir: fakeHome
    });
    assert.strictEqual(res.path, null);
    assert.ok(res.error && res.error.includes("does not point to an executable"));

    console.log("PASS: finch-lsp binary discovery precedence");
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

async function testMockSplitChunkChildProcess() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "finch-vscode-mock-"));
  const mockServerPath = path.join(tmpDir, "mock-lsp.js");

  const mockCode = `
"use strict";
const { encodeMessage, LspFrameDecoder } = require(${JSON.stringify(path.join(__dirname, "lsp-client.js"))});

function writeChunked(msg) {
  const buf = encodeMessage(msg);
  // Deliberately split frame into tiny 5-byte chunks over stdout pipe
  let offset = 0;
  function next() {
    if (offset >= buf.length) return;
    process.stdout.write(buf.subarray(offset, offset + 5));
    offset += 5;
    if (offset < buf.length) setImmediate(next);
  }
  next();
}

let shutdownSeen = false;
const decoder = new LspFrameDecoder({
  onMessage(msg) {
    if (msg.method === "initialize") {
      writeChunked({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          capabilities: { hoverProvider: true, textDocumentSync: { openClose: true, change: 2 } },
          serverInfo: { name: "mock-finch-lsp", version: "0.1.0" }
        }
      });
    } else if (msg.method === "textDocument/didOpen") {
      writeChunked({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {
          uri: msg.params.textDocument.uri,
          diagnostics: [{
            range: { start: { line: 0, character: 0 }, end: { line: 0, character: 5 } },
            severity: 1,
            code: "E0001",
            source: "finch",
            message: "mock diagnostic 🐦",
            relatedInformation: [{
              location: {
                uri: msg.params.textDocument.uri,
                range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } }
              },
              message: "related note"
            }]
          }]
        }
      });
    } else if (msg.method === "textDocument/hover") {
      writeChunked({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          contents: { kind: "markdown", value: "\`\`\`finch\\nlet bird: String // 🐦 👨‍👩‍👧‍👦\\n\`\`\`" }
        }
      });
    } else if (msg.method === "shutdown") {
      shutdownSeen = true;
      writeChunked({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(shutdownSeen ? 0 : 1);
    }
  }
});

process.stdin.on("data", (chunk) => decoder.push(chunk));
`;

  fs.writeFileSync(mockServerPath, mockCode, "utf8");

  try {
    const client = new FinchLspClient({
      command: process.execPath,
      args: [mockServerPath]
    });

    const exitPromise = new Promise((resolve) => client.once("exit", resolve));
    const init = await client.start({ rootUri: pathToFileURL(tmpDir).toString() });
    assert.strictEqual(init.serverInfo.name, "mock-finch-lsp");

    const diagPromise = new Promise((resolve) =>
      client.once("notification:textDocument/publishDiagnostics", resolve)
    );
    const docUri = pathToFileURL(path.join(tmpDir, "hello.finch")).toString();
    client.didOpen(docUri, "finch", 1, 'let bird = "🐦 👨‍👩‍👧‍👦"\n');

    const diagParams = await diagPromise;
    assert.strictEqual(diagParams.uri, docUri);
    assert.strictEqual(diagParams.diagnostics.length, 1);
    assert.strictEqual(diagParams.diagnostics[0].message, "mock diagnostic 🐦");
    assert.strictEqual(diagParams.diagnostics[0].relatedInformation.length, 1);

    const hover = await client.hover(docUri, { line: 0, character: 5 });
    assert.ok(hover && hover.contents && hover.contents.value.includes("🐦 👨‍👩‍👧‍👦"));

    await client.stop();
    const exitInfo = await exitPromise;
    assert.strictEqual(exitInfo.code, 0);
    assert.strictEqual(exitInfo.unexpected, false);

    console.log("PASS: Mock split-chunk pipe LSP lifecycle");
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function testRealFinchLspEndToEnd() {
  const found = findFinchLspBinary();
  if (!found.path) {
    console.log("SKIP: Real finch-lsp binary not installed on this machine.");
    return;
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "finch-vscode-e2e-"));
  const filePath = path.join(tmpDir, "main.finch");
  const fileUri = pathToFileURL(filePath).toString();
  const rootUri = pathToFileURL(tmpDir).toString();

  const brokenSource = [
    "func greet(name: String) -> String {",
    '    let badge = "🐦 Finch"',
    '    return "\\(badge): \\(name)"',
    "}",
    "",
    "func main() {",
    "    let msg: Int = greet(name: \"world\")",
    "    print(msg)",
    "}",
    ""
  ].join("\n");

  fs.writeFileSync(filePath, brokenSource, "utf8");

  const client = new FinchLspClient({
    command: found.path,
    cwd: tmpDir
  });

  try {
    const exitPromise = new Promise((resolve) => client.once("exit", resolve));
    const init = await client.start({
      rootUri,
      rootPath: tmpDir,
      workspaceFolders: [{ uri: rootUri, name: "e2e" }]
    });

    assert.strictEqual(init.serverInfo.name, "finch-lsp");
    assert.strictEqual(init.capabilities.hoverProvider, true);
    assert.strictEqual(init.capabilities.inlayHintProvider, true);
    assert.strictEqual(init.capabilities.definitionProvider, true);
    assert.strictEqual(init.capabilities.referencesProvider, true);
    assert.strictEqual(init.capabilities.documentSymbolProvider, true);
    assert.strictEqual(init.capabilities.workspaceSymbolProvider, true);

    // 1. didOpen with type error -> expect publishDiagnostics with an error.
    const diagErrPromise = new Promise((resolve) =>
      client.once("notification:textDocument/publishDiagnostics", resolve)
    );
    client.didOpen(fileUri, "finch", 1, brokenSource);
    const diagErr = await diagErrPromise;
    assert.strictEqual(diagErr.uri, fileUri);
    assert.ok(
      diagErr.diagnostics.length >= 1,
      `Expected >= 1 diagnostic for Int vs String mismatch, got ${JSON.stringify(diagErr)}`
    );

    // 2. Incremental didChange fixing `Int` -> `String` -> expect 0 diagnostics.
    const diagOkPromise = new Promise((resolve) =>
      client.once("notification:textDocument/publishDiagnostics", resolve)
    );
    // Line 6: "    let msg: Int = greet(name: \"world\")"
    // "Int" is at columns 13..16
    client.didChange(fileUri, 2, [
      {
        range: {
          start: { line: 6, character: 13 },
          end: { line: 6, character: 16 }
        },
        rangeLength: 3,
        text: "String"
      }
    ]);
    const diagOk = await diagOkPromise;
    assert.strictEqual(diagOk.uri, fileUri);
    assert.strictEqual(
      diagOk.diagnostics.length,
      0,
      `Expected 0 diagnostics after incremental fix, got ${JSON.stringify(diagOk.diagnostics)}`
    );

    // 3. Hover on `greet` call on line 6, col 24 ("    let msg: String = greet(...")
    const hover = await client.hover(fileUri, { line: 6, character: 24 });
    assert.ok(hover && hover.contents && hover.contents.value.includes("greet"), `Unexpected hover: ${JSON.stringify(hover)}`);

    // Only badge is inferred. The parameter and msg have explicit types.
    const hints = await client.inlayHints(fileUri, {
      start: { line: 0, character: 0 }, end: { line: 9, character: 0 }
    });
    assert.deepStrictEqual(hints, [{
      kind: 1, label: ": String", position: { line: 1, character: 13 }
    }]);

    // 4. Go to Definition on `greet` call -> jumps to line 0
    const def = await client.definition(fileUri, { line: 6, character: 24 });
    assert.ok(def && def.uri === fileUri && def.range.start.line === 0, `Unexpected definition: ${JSON.stringify(def)}`);

    // 5. Document symbols -> includes `greet` and `main`
    const syms = await client.documentSymbol(fileUri);
    assert.ok(Array.isArray(syms) && syms.some((s) => s.name === "greet") && syms.some((s) => s.name === "main"));

    // 6. Workspace symbols -> finds `greet`
    const wsyms = await client.workspaceSymbol("greet");
    assert.ok(Array.isArray(wsyms) && wsyms.some((s) => s.name === "greet"));

    // 7. Signature help inside `greet(` (line 6, col 28)
    const sigHelp = await client.signatureHelp(fileUri, { line: 6, character: 28 });
    assert.ok(sigHelp && Array.isArray(sigHelp.signatures) && sigHelp.signatures.length >= 1);

    // 8. Clean shutdown -> exit
    await client.stop();
    const exitInfo = await exitPromise;
    assert.strictEqual(exitInfo.code, 0);
    assert.strictEqual(exitInfo.unexpected, false);

    console.log(`PASS: Real finch-lsp end-to-end (${found.path})`);
  } finally {
    await client.stop().catch(() => {});
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  await testFramingAndUtf8();
  testBinaryDiscovery();
  await testMockSplitChunkChildProcess();
  await testRealFinchLspEndToEnd();
  console.log("ALL LSP CLIENT TESTS PASSED");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
