# Project: Building a Concurrent Website Archiver

In this project walkthrough, you will build **`web_archiver`** — a real, Go-style native command-line utility in Finch that snapshots a website concurrently over HTTPS/HTTP2, rewrites internal links so the snapshot opens offline in any browser, optionally writes `.gz` copies, indexes every resource into both SQLite and JSON manifests, and prints a color-coded structured log stream plus an overlapping **Concurrency Span Waterfall**.

Along the way, you will combine almost the entire batteries-included standard library in one idiomatic, data-race-free package:

| Module | Role in `web_archiver` |
| :--- | :--- |
| `process` | Reads `process.args()` and `currentPid()` for CLI flags and default output paths. |
| `http` | `Client<T: HttpTransport>`, `NativeHttpTransport` (HTTPS/HTTP2), `DefaultHeadersTransport`, `RetryingTransport`, and `MockHttpTransport`. |
| `fs` | `FileSystem` trait (`OsFs` in production, `MemFs` in tests), `createDirAll`, `atomicWriteBytes`, and `atomicWriteString`. |
| `sql` & `sqlite` | Database-agnostic `SqlExecutor` (`ManifestStore<DB>`), `SqliteDb`, and `MockSqlDb`. |
| `regex` | Linear-time extraction of `<a>`, `<iframe>`, `<link>`, `<script>`, `<img>`, CSS `url(...)`, `toc*.js`, and `window.path_to_searchindex_js` references. |
| `tasks` & `sync` | Structured `withScope` streaming green threads, `Atomic<Int>` in-flight tracking, optional `Semaphore` concurrency gating, `Mutex`, and a `Service<FrontierState>` actor for URL deduplication. |
| `hash` & `compress` | `hash.sha256Hex` payload digests (for integrity & duplicate detection) and `compress.gzip` companion files. |
| `datetime` & `json` | Physical UTC wall-clock timestamps (`Instant.now().toRfc3339()` / `.toEpochMillis()`) and RFC 8259 JSON manifest encoding. |
| `log` & `trace` | Custom `LogFormatter` with ANSI/Unicode badges, `FanoutSink`, `RedactingSink`, `InMemoryExporter`, W3C `traceparent`, and span waterfall rendering. |

The complete, runnable package lives in `examples/web_archiver/`, alongside a compact standalone companion script (`examples/doh_dns_racer.finch`) that races Cloudflare and Google DNS-over-HTTPS resolvers with `par let`.

---

## 1. Package Layout

Because every directory in Finch forms a module, all files under `src/` share one namespace without boilerplate re-exports:

```text
examples/web_archiver/
├── finch.toml
└── src/
    ├── cli.finch           # ArchiveConfig, CliError, process.args() parser & usage text
    ├── url_rewrite.finch   # URL resolution, same-origin + --no-parent filter, regex extraction & rewriting
    ├── logger.finch        # ArchiverLogFormatter, FanoutSink + RedactingSink, span waterfall
    ├── manifest.finch      # ArchivedEntry, ArchiveManifest, ManifestStore<DB: SqlExecutor>
    ├── crawler.finch       # Service<FrontierState> actor, streaming green-thread fan-out, Archiver<T, FS, DB>
    ├── main.finch          # Live CLI entrypoint wiring NativeHttpTransport + OsFs + SqliteDb
    └── archiver_test.finch # Offline deterministic @Test suite using mocks & MemFs
```

The manifest `finch.toml` needs no external dependencies — everything comes from Finch's standard library:

```toml
[package]
name = "web_archiver"
version = "0.1.0"
```

---

## 2. Parsing CLI Flags (`process` & `strings`)

A Go-style CLI tool should parse cleanly into a typed, immutable struct and separate `process.args()` (which includes `argv[0]`) from a pure `parseCliArgs(_ args: [String])` function so every flag and error path is unit-testable without spawning subprocesses:

```finch
import http
import strings

struct ArchiveConfig: Equatable, Debug {
    let seedUrl: String
    let outDir: String
    let maxPages: Int
    let maxDepth: Int
    let concurrency: Int
    let gzip: Bool
    let showHelp: Bool
}

enum CliError: Equatable, Debug {
    case unknownFlag(String)
    case missingValue(String)
    case invalidNumber(String, String)
    case invalidUrl(String)
}

func parseNonNegativeInt(_ flag: String, _ raw: String) -> Result<Int, CliError> {
    let n = strings.parseInt(raw).mapError { _ in CliError.invalidNumber(flag, raw) }?
    if n < 0 {
        return .err(.invalidNumber(flag, raw))
    }
    return .ok(n)
}

func parseCliArgs(_ args: [String]) -> Result<ArchiveConfig, CliError> {
    var seedUrl = "https://www.iana.org/domains/reserved"
    var outDir = ""
    var maxPages = 1000
    var maxDepth = 64
    var concurrency = 0
    var gzip = false
    var showHelp = false

    var i = 0
    while i < args.count {
        let arg = args[i]
        if arg == "--help" || arg == "-h" {
            showHelp = true
            i += 1
        } else if arg == "--gzip" {
            gzip = true
            i += 1
        } else if arg == "--out" {
            if i + 1 >= args.count { return .err(.missingValue(arg)) }
            outDir = args[i + 1]
            i += 2
        } else if arg == "--max-pages" {
            if i + 1 >= args.count { return .err(.missingValue(arg)) }
            maxPages = parseNonNegativeInt(arg, args[i + 1])?
            i += 2
        } else if arg == "--concurrency" {
            if i + 1 >= args.count { return .err(.missingValue(arg)) }
            concurrency = parseNonNegativeInt(arg, args[i + 1])?
            i += 2
        } else if arg.hasPrefix("-") {
            return .err(.unknownFlag(arg))
        } else {
            seedUrl = arg
            i += 1
        }
    }

    if !showHelp {
        let _ = http.Url.parse(seedUrl).mapError { _ in CliError.invalidUrl(seedUrl) }?
    }
    return .ok(ArchiveConfig(
        seedUrl: seedUrl,
        outDir: outDir,
        maxPages: maxPages,
        maxDepth: maxDepth,
        concurrency: concurrency,
        gzip: gzip,
        showHelp: showHelp
    ))
}

func main() {
    let parsed = parseCliArgs([
        "https://example.com",
        "--out", "/tmp/snap",
        "--max-pages", "10",
        "--concurrency", "6",
        "--gzip",
    ])
    match parsed {
        case let .ok(cfg) => {
            assert(cfg.seedUrl == "https://example.com")
            assert(cfg.maxPages == 10)
            assert(cfg.concurrency == 6)
            assert(cfg.gzip)
        }
        case .err(_) => assert(false)
    }
    assert(parseCliArgs(["--unknown"]) == .err(.unknownFlag("--unknown")))
    assert(parseCliArgs(["--max-pages", "-1"]) == .err(.invalidNumber("--max-pages", "-1")))
}
```

When `--out` is omitted, `main.finch` calls `fs.OsFs.default().tempDir()` combined with `process.currentPid()` and the current epoch millisecond so running `finch run` with no arguments never pollutes your working directory.

---

## 3. Trait-Based Architecture & Middleware

The key to making a networked CLI both fast in production and 100% deterministic in tests is parameterizing over Finch's three standard-library I/O traits:

- **`T: http.HttpTransport & Send`** — satisfied by `NativeHttpTransport`, `DefaultHeadersTransport`, `RetryingTransport`, and `MockHttpTransport`.
- **`FS: fs.FileSystem`** — satisfied by `OsFs` and `MemFs`.
- **`DB: sql.SqlExecutor`** — satisfied by `SqliteDb`, `SqlitePool`, and `MockSqlDb`.

In `main.finch`, we wrap `NativeHttpTransport` in two zero-boilerplate middleware layers (a `User-Agent` header plus bounded retries for transient `429`/`5xx`/transport failures):

```finch
import http

func buildLiveClient() -> http.Client<http.RetryingTransport<http.DefaultHeadersTransport<http.NativeHttpTransport>>> {
    let base = http.NativeHttpTransport()
    let headers = http.Headers.empty().set("User-Agent", "finch-web-archiver/0.1")
    let withHeaders = http.DefaultHeadersTransport(inner: base, defaults: headers)
    let retrying = http.RetryingTransport(inner: withHeaders, maxAttempts: 3, delayMs: 150)
    return http.clientWithTransport(retrying)
}

func fetchWithRetry<T: http.HttpTransport>(_ client: http.Client<T>, url: String) -> Result<Int, http.HttpError> {
    let resp = client.get(url)?
    return .ok(resp.status)
}

func main() {
    // Offline check using the exact same middleware stack over MockHttpTransport:
    let mock = http.MockHttpTransport.create()
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.text(503, "busy")))
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.ok("recovered")))

    let headers = http.Headers.empty().set("User-Agent", "finch-web-archiver/0.1")
    let stack = http.RetryingTransport(
        inner: http.DefaultHeadersTransport(inner: mock, defaults: headers),
        maxAttempts: 3,
        delayMs: 0
    )
    let client = http.clientWithTransport(stack)
    assert(fetchWithRetry(client, url: "https://example.test/") == .ok(200))
    assert(mock.requestCount() == 2)
    assert(mock.recordedRequests()[0].headers.get("User-Agent") == .some("finch-web-archiver/0.1"))
}
```

> **Note on task isolation:** Because `SqliteDb` and `MockSqlDb` are single-connection (non-`Send`), `Archiver` keeps the `ManifestStore<DB>` strictly on the parent green thread. Only the `Send` HTTP client, logger, tracer, and `Service<FrontierState>` actor handle cross into spawned worker tasks.

---

## 4. Regex Link Extraction, `--no-parent` Scoping & Offline Rewriting

By default, `web_archiver` archives an **entire site under the seed URL's web root** (`--no-parent` + `--page-requisites` semantics). For example, archiving `https://withzombies.github.io/finch-lang/` writes `index.html`, `getting-started.html`, `stdlib/intro.html`, `css/...`, and `fonts/...` directly at the root of `--out`, while archiving `https://www.iana.org/domains/reserved` scopes HTML pages to `/domains/` (writing `reserved/index.html`) and places same-origin assets outside `/domains/` (like `/static/css/site.css`) under `_root/static/css/site.css` so `relativePath` never escapes above `--out`.

`src/url_rewrite.finch` performs this in four clean steps:

1. **Strip `#fragment` and normalize `.` / `..`** segments in `resolveUrl`, deduplicating `.../dir/` and `.../dir/index.html` via `urlDedupKey`.
2. **Enforce strict same-origin and `--no-parent` scoping** (`isSameOrigin` on every URL; `isWithinWebRoot` via `webRootPrefix` on all HTML pages, while permitting same-origin page-requisite assets so every archived page renders completely offline). External hosts (such as `https://github.com/...`) are never fetched and their links stay intact.
3. **Map URLs to clean root-relative local paths** (`webRoot` stripped for in-root URLs, `_root/...` for same-origin assets outside `webRoot`, plus a short SHA-256 suffix when a query string is present).
4. **Extract and rewrite references with `regex.Regex`**: `<a>` and `<iframe>` (e.g. mdBook's `toc.html`) as HTML pages; `<link>` (skipping `canonical`, `alternate`, `preconnect`, `dns-prefetch`, and `edit`), `<script>`, and `<img>` as assets; CSS `url(...)` fonts/images (ignoring `data:` URIs); mdBook `toc*.js` chapter links; and `window.path_to_searchindex_js` search indexes.

```finch
import http
import regex

func relativePath(from fromFile: String, to toFile: String) -> String {
    let fromParts = fromFile.split(separator: "/")
    let toParts = toFile.split(separator: "/")
    var fromDirs: [String] = []
    if fromParts.count > 1 {
        var i = 0
        while i < fromParts.count - 1 {
            if !fromParts[i].isEmpty { fromDirs = fromDirs.appending(fromParts[i]) }
            i += 1
        }
    }
    var toClean: [String] = []
    var k = 0
    while k < toParts.count {
        if !toParts[k].isEmpty { toClean = toClean.appending(toParts[k]) }
        k += 1
    }
    var common = 0
    while common < fromDirs.count && common < toClean.count - 1 {
        if fromDirs[common] == toClean[common] { common += 1 } else { break }
    }
    var out: [String] = []
    var up = fromDirs.count - common
    while up > 0 {
        out = out.appending("..")
        up -= 1
    }
    var j = common
    while j < toClean.count {
        out = out.appending(toClean[j])
        j += 1
    }
    return out.join("/")
}

func main() {
    assert(relativePath(from: "domains/reserved/index.html", to: "static/css/site.css") == "../../static/css/site.css")
    assert(relativePath(from: "index.html", to: "about/index.html") == "about/index.html")

    match regex.Regex.compile("(?i)<(a|link|script|img)\\s+[^>]*>") {
        case let .ok(re) => {
            let html = "<link href=\"/a.css\"><a href=\"/about\">About</a>"
            let found = re.findAll(html, maxMatches: 0)
            assert(found.count == 2)
        }
        case .err(_) => assert(false)
    }
}
```

---

## 5. Streaming Green-Thread Fan-Out (`Service` + `Atomic` + Optional `Semaphore`)

Multiple concurrent green threads discover links simultaneously while fetching pages and assets. To guarantee zero duplicate fetches and count **only HTML pages** against `--max-pages` (default `1000`, `0` = unlimited; page-requisite assets are always fetched even at `--max-pages` or `--max-depth`), `crawler.finch` keeps the frontier inside a **`Service<FrontierState>` actor**.

To avoid lockstep BFS wave stalls, the coordinator spawns a green thread for every newly discovered URL immediately inside `withScope`, tracking active tasks with `sync.Atomic<Int>` (decremented via `scoped { ... } onExit: { let _ = inFlight.add(-1) }`) and recording `peak_concurrency`. Concurrency is **unbounded by default** (`--concurrency 0`); pass `--concurrency <k>` to gate in-flight requests with `sync.Semaphore(k)`:

```finch
import sync

class FrontierState {
    var visited: [String: Bool]
    var wave: [String]
    let maxPages: Int
}

impl FrontierState {
    func enqueue(_ url: String) -> Bool {
        if self.visited.count >= self.maxPages || self.visited.containsKey(url) {
            return false
        }
        self.visited[url] = true
        self.wave = self.wave.appending(url)
        return true
    }

    func drain() -> [String] {
        let batch = self.wave
        let empty: [String] = []
        self.wave = empty
        return batch
    }
}

func makeFrontier() -> Result<FrontierState, Never> {
    let v: [String: Bool] = [:]
    let w: [String] = []
    return .ok(FrontierState(visited: v, wave: w, maxPages: 3))
}

func main() {
    let processed = Mutex(0)
    let sem = sync.Semaphore(2)
    let _: Void = withScope { scope in
        let actor = sync.Service<FrontierState>()
        match scope.serve(actor, makeFrontier) {
            case .err(_) => assert(false)
            case .ok(_) => {
                // Concurrent workers propose duplicate URLs; the actor deduplicates atomically.
                let _: Void = withScope { workers in
                    let urls = ["https://a.test/", "https://a.test/1", "https://a.test/1", "https://a.test/2", "https://a.test/3"]
                    var i = 0
                    while i < urls.count {
                        let u = urls[i]
                        workers.spawn {
                            let _ = sem.withPermit {
                                let _ = actor.call { st in st.enqueue(u) }
                                let _ = processed.update { n in n + 1 }
                                return ()
                            }
                        }
                        i += 1
                    }
                    return ()
                }
                let empty: [String] = []
                let batch = (actor.call { st in st.drain() }).unwrapOr(empty)
                assert(batch.count == 3)
            }
        }
        return ()
    }
    assert(processed.read() == 5)
}
```

When `scope` exits, Finch automatically drains every spawned worker and cleanly shuts down the `FrontierState` actor — no detached tasks, no manual `WaitGroup`, and no dangling goroutines.

---

## 6. Structured Logging & Distributed Tracing (`log` & `trace`)

`src/logger.finch` implements `ArchiverLogFormatter: log.LogFormatter` to emit colored ANSI/Unicode severity badges (`● INFO `, `◆ DEBUG`, `▲ WARN `, `✖ ERROR`), RFC 3339 UTC timestamps, and `key=value` attributes. It then composes two sinks with `log.FanoutSink`:

1. `log.ConsoleSink(formatter: ArchiverLogFormatter.color())` for crisp terminal output.
2. `log.makeRedactingSink(memorySink)` so an in-memory audit buffer captures every structured event while automatically scrubbing sensitive keys (`authorization`, `api_key`, `token`, `password`, `secret`, `cookie`).

```finch
import log
import trace

struct BadgeFormatter: Equatable, Debug {
    let tag: String
}

impl log.LogFormatter for BadgeFormatter {
    func format(_ record: log.LogRecord) -> String {
        let badge = match record.level {
            case .info => "[● INFO ]"
            case .warn => "[▲ WARN ]"
            case .error => "[✖ ERROR]"
            case .debug => "[◆ DEBUG]"
            case .trace => "[· TRACE]"
        }
        var out = "\(badge) [\(self.tag)] \(record.message)"
        var i = 0
        while i < record.attrs.count {
            let a = record.attrs[i]
            out = out + " \(a.key)=\(a.value)"
            i += 1
        }
        return out
    }
}

func main() {
    let audit = log.MemorySink.create()
    let redacted = log.makeRedactingSink(audit)
    let logger = log.makeLogger(sink: redacted, target: "archiver")

    let exporter = trace.InMemoryExporter.create()
    let tracer = trace.makeTracer(serviceName: "web-archiver", exporter: exporter)

    let _: Void = tracer.withSpan(name: "archive.crawl") { root in
        let tp = root.context.toTraceparent()
        assert(tp.hasPrefix("00-"))
        logger.info("fetched /", attrs: [
            log.Attr.int("status", 200),
            log.Attr.str("authorization", "Bearer top-secret"),
        ])
        return ()
    }

    let line = audit.formatAll(using: log.TextFormatter.compact())[0]
    assert(line.contains("status=200"))
    assert(line.contains("[REDACTED]"))
    assert(!line.contains("top-secret"))
    assert(exporter.count() == 1)
}
```

Each concurrent HTTP request creates a child span linked to `root.context`, attaches the W3C `traceparent` header to the outgoing `http.Request`, and records real wall-clock `start_ms` / `duration_ms` attributes from `datetime.Instant.now().toEpochMillis()`. At the end of the run, `renderSpanWaterfall` renders the timeline and computes `speedup = sum(child) / wall`.

---

## 7. Atomic Writes, Gzip, SHA-256 & SQLite/JSON Manifests

After all frontier waves finish (so the complete `url → localPath` lookup map is known), `Archiver.persist`:

1. Rewrites HTML links to relative local paths.
2. Creates parent directories with `filesystem.createDirAll`.
3. Saves each file atomically with `filesystem.atomicWriteBytes` (temp file + fsync + rename on `OsFs`).
4. When `--gzip` is set, writes a sibling `.gz` file via `compress.gzip`.
5. Computes `hash.sha256Hex` digests and tracks unique vs duplicate payloads.
6. Inserts every row into `ManifestStore<DB>` (`manifest.sqlite`) and writes a machine-readable `manifest.json` using `json.encode` on each flat `ArchivedEntry`.

```finch
import compress
import fs
import hash
import sql
import sqlite

func main() {
    let mem = fs.MemFs.empty()
    let body = "body { color: #111; }".utf8.toArray()
    let digest = hash.sha256Hex(body)
    assert(digest.count == 64)

    assert(mem.createDirAll("/snap/css") == .ok(()))
    assert(mem.atomicWriteBytes("/snap/css/site.css", body) == .ok(()))

    match compress.gzip(body) {
        case let .ok(gz) => {
            assert(mem.atomicWriteBytes("/snap/css/site.css.gz", gz) == .ok(()))
            assert(compress.gunzipString(gz) == .ok("body { color: #111; }"))
        }
        case .err(_) => assert(false)
    }

    match sqlite.SqliteDb.openInMemory() {
        case let .ok(db) => {
            let ddl = "CREATE TABLE entries (local_path TEXT NOT NULL, bytes INTEGER NOT NULL, sha256 TEXT NOT NULL)"
            match sql.exec(db, ddl) {
                case .ok(_) => {}
                case .err(_) => assert(false)
            }
            match sql.exec(db, "INSERT INTO entries (local_path, bytes, sha256) VALUES ($1, $2, $3)", params: [
                .text("css/site.css"),
                .int(body.count),
                .text(digest),
            ]) {
                case .ok(_) => {}
                case .err(_) => assert(false)
            }
            match sql.queryOne(db, "SELECT COUNT(*) AS n FROM entries", decodeRow: { r in r.int("n") }) {
                case let .ok(n) => assert(n == 1)
                case .err(_) => assert(false)
            }
        }
        case .err(_) => assert(false)
    }
}
```

---

## 8. Running Tests Offline & Live Against the Internet

### Run the deterministic `@Test` suite

```sh
finch test --manifest-path examples/web_archiver/finch.toml
```

All 11 tests run completely offline in milliseconds using `MockHttpTransport`, `MemFs`, `MockSqlDb`, and `:memory:` `SqliteDb`:

```text
running 11 tests
test testCliParsingDefaultsAndFlags ... ok
test testCliParsingErrors ... ok
test testUrlResolutionAndLocalPaths ... ok
test testExtractAndRewriteHtmlLinks ... ok
test testArchiverLogFormatterAndRedaction ... ok
test testManifestStoreMockSqlDb ... ok
test testArchiverEndToEndOfflineWithMemFsAndMocks ... ok
test testRenderSpanWaterfallSpeedup ... ok
test testWebRootPrefixAndBoundaryScoping ... ok
test testCanonicalLinkSafetyIframeCssAndTocExtraction ... ok
test testWholeSiteMultiHopNoParentAndAssetBudget ... ok
test result: ok. 11 passed; 0 failed
```

### Archive an entire live HTTPS/HTTP2 site

With whole-site defaults (`--max-pages 1000`, `--max-depth 64`, `--concurrency 0` unbounded streaming fan-out), passing a site root archives every in-root HTML page and all page-requisite CSS, JS, images, and fonts directly into `--out` while never leaving the host or parent path:

```sh
finch run --manifest-path examples/web_archiver/finch.toml -- \
  https://withzombies.github.io/finch-lang/ \
  --out /tmp/finch-book-archive
```

Captured summary from a live whole-site crawl of the Finch Programming Language book (65/65 resources over **HTTP/2**, all 29 chapters plus `index.html`, `toc.html`, `print.html`, `toc-*.js`, `searchindex-*.js`, CSS, JS, SVGs, and 11 `.woff2` fonts, zero external `github.com` fetches):

```text
Archive Summary (SQLite + JSON Manifest)
--------------------------------------------------------------------------------
  output_dir:     /tmp/finch-book-archive
  manifest_db:    /tmp/finch-book-archive/manifest.sqlite
  manifest_json:  /tmp/finch-book-archive/manifest.json
  entries:        total=65  ok=65  pages=32  assets=33  http2=65
  payload:        total=3.8 MB  unique_sha256=64  duplicates=1  gzip=false
  latency:        avg=125ms  min=39ms  max=322ms  wall=3067ms
  concurrency:    limit=unbounded  peak_concurrency=57
  audit_logs:     67 records captured (redacted fanout)

Concurrency Span Waterfall (trace=ed1594ab029f204e..., total=2593ms)
...
Summary: wall=2593ms  sum(child)=8169ms  speedup=3.15x  spans=66
```

You can also run a bounded, gzip-compressed crawl with explicit limits (for example `--max-pages 5 --max-depth 2 --concurrency 4 --gzip`):

```sh
finch run --manifest-path examples/web_archiver/finch.toml -- \
  https://www.iana.org/domains/reserved \
  --out /tmp/finch-iana-snap \
  --max-pages 6 \
  --max-depth 1 \
  --concurrency 4 \
  --gzip
```

Captured output from a live run against `iana.org` (6/6 resources negotiated over **HTTP/2**, compressed with gzip, and achieving a **2.22x** concurrency speedup):

```text
================================================================================
  FINCH WEB ARCHIVER — Concurrent HTTPS/HTTP2 Site Snapshot & Trace Waterfall
================================================================================

2026-12-17T17:57:35.534279Z [● INFO ] [web_archiver] starting archive crawl seed=https://www.iana.org/domains/reserved out=/tmp/finch-iana-snap max_pages=6 max_depth=1 concurrency=4 trace_id=ed1594ab029f204e
2026-12-17T17:57:35.633703Z [● INFO ] [web_archiver] fetched /domains/reserved depth=0 status=200 proto=HTTP/2 bytes=8673 sha256=02bff385f8b7 ms=84
2026-12-17T17:57:35.683543Z [● INFO ] [web_archiver] fetched /static/img/bookmark_icon.e14a2530b3e9.ico depth=1 status=200 proto=HTTP/2 bytes=7406 sha256=24bfb441173c ms=49
2026-12-17T17:57:35.686102Z [● INFO ] [web_archiver] fetched /static/js/dtable.46ee921d4414.js depth=1 status=200 proto=HTTP/2 bytes=2824 sha256=437fad66b669 ms=51
2026-12-17T17:57:35.781557Z [● INFO ] [web_archiver] fetched /static/js/jquery.a8e7cabd4d49.js depth=1 status=200 proto=HTTP/2 bytes=78748 sha256=39a546ea9ad9 ms=144
2026-12-17T17:57:35.790373Z [● INFO ] [web_archiver] fetched /static/css/iana_website.68dd615b61e5.css depth=1 status=200 proto=HTTP/2 bytes=121482 sha256=da1cf0c0c131 ms=151
2026-12-17T17:57:35.802152Z [● INFO ] [web_archiver] fetched /static/js/relative-time.afe302b05f0d.js depth=1 status=200 proto=HTTP/2 bytes=3262 sha256=bfefd8266777 ms=118
2026-12-17T17:57:35.884399Z [● INFO ] [web_archiver] archive complete entries=6 pages=1 assets=5 bytes=222413 ms=350

Archived Resources
--------------------------------------------------------------------------------
OK  200 HTTP/2   d0    8.4 KB   84ms  domains/reserved/index.html        [gz]
OK  200 HTTP/2   d1    7.2 KB   49ms  static/img/bookmark_icon.e14a25... [gz]
OK  200 HTTP/2   d1    2.7 KB   51ms  static/js/dtable.46ee921d4414.js   [gz]
OK  200 HTTP/2   d1   76.9 KB  144ms  static/js/jquery.a8e7cabd4d49.js   [gz]
OK  200 HTTP/2   d1  118.6 KB  151ms  static/css/iana_website.68dd615... [gz]
OK  200 HTTP/2   d1    3.1 KB  118ms  static/js/relative-time.afe302b... [gz]

Archive Summary (SQLite + JSON Manifest)
--------------------------------------------------------------------------------
  output_dir:     /tmp/finch-iana-snap
  manifest_db:    /tmp/finch-iana-snap/manifest.sqlite
  manifest_json:  /tmp/finch-iana-snap/manifest.json
  entries:        total=6  ok=6  pages=1  assets=5  http2=6
  payload:        total=217.2 KB  unique_sha256=6  duplicates=0  gzip=true
  latency:        avg=99ms  min=49ms  max=151ms  wall=350ms
  audit_logs:     8 records captured (redacted fanout)

Concurrency Span Waterfall (trace=ed1594ab029f204e..., total=268ms)
SPAN                             │0ms                                  268ms│      DUR  SPAN_ID
─────────────────────────────────┼──────────────────────────────────────────┼────────────────────
● archive.crawl                  │██████████████████████████████████████████│    268ms  76b6f8fe
├─ get /domains/reserved         │█████████████·····························│     84ms  743b8e70
├─ get /static/img/bookmark_i... │···············███████····················│     49ms  d7e278d5
├─ get /static/js/dtable.46ee... │···············███████····················│     51ms  77fa3156
├─ get /static/js/jquery.a8e7... │···············██████████████████████·····│    144ms  dc7f6d95
├─ get /static/css/iana_websi... │···············███████████████████████····│    151ms  6c34907c
├─ get /static/js/relative-ti... │·······················██████████████████·│    118ms  c77c12b2
─────────────────────────────────┴──────────────────────────────────────────┴────────────────────
Summary: wall=268ms  sum(child)=597ms  speedup=2.22x  spans=7
```

Notice `Semaphore(4)` in action right in the waterfall: four depth-1 assets launch immediately after `/domains/reserved` finishes, and the fifth (`relative-time.afe302b05f0d.js`) begins the instant `bookmark_icon.e14a2530b3e9.ico` releases its permit.

### Inspecting the generated SQLite manifest & offline links

```sh
sqlite3 /tmp/finch-iana-snap/manifest.sqlite \
  "SELECT local_path, status, http_version, depth, bytes, gzipped FROM archived_entries ORDER BY id;"
```

```text
local_path                                status  http_version  depth  bytes   gzipped
domains/reserved/index.html               200     HTTP/2        0      8691    1
static/img/bookmark_icon.e14a2530b3e9.ico 200     HTTP/2        1      7406    1
static/js/dtable.46ee921d4414.js          200     HTTP/2        1      2824    1
static/js/jquery.a8e7cabd4d49.js          200     HTTP/2        1      78748   1
static/css/iana_website.68dd615b61e5.css  200     HTTP/2        1      121482  1
static/js/relative-time.afe302b05f0d.js   200     HTTP/2        1      3262    1
```

And inside `/tmp/finch-iana-snap/domains/reserved/index.html`, all five archived links were rewritten to relative offline paths:

```html
href="../../static/css/iana_website.68dd615b61e5.css"
href="../../static/img/bookmark_icon.e14a2530b3e9.ico"
src="../../static/js/jquery.a8e7cabd4d49.js"
src="../../static/js/dtable.46ee921d4414.js"
src="../../static/js/relative-time.afe302b05f0d.js"
```

---

## 9. Companion Script: DNS-over-HTTPS Racer (`par let`)

If you want a compact single-file script showcasing `par let` racing and actor caching without a `finch.toml` package, explore `examples/doh_dns_racer.finch`. It races Cloudflare (`https://cloudflare-dns.com/dns-query`) against Google (`https://dns.google/resolve`) concurrently for each hostname, caches winning answers in `Service<DnsCacheState>`, and prints a leaderboard:

```sh
finchc test examples/doh_dns_racer.finch
finchc run examples/doh_dns_racer.finch
```

```text
Race Leaderboard
--------------------------------------------------------------------------
HOSTNAME          WINNER           CF   GOOG  IP ADDRESSES
--------------------------------------------------------------------------
example.com       cloudflare     86ms   96ms  104.20.23.154, 172.66.147.243
rust-lang.org     cloudflare     45ms   68ms  185.199.111.153, 185.199.110.153, 185.199.108.153, 185.199.109.153
github.com        cloudflare     45ms   66ms  140.82.114.3
cloudflare.com    cloudflare     43ms   72ms  104.16.132.229, 104.16.133.229
example.com       cache             -      -  104.20.23.154, 172.66.147.243
--------------------------------------------------------------------------
Wins: cloudflare=4  google=0  cache_hits=1  cached_entries=4  misses=4  spans=14
```
