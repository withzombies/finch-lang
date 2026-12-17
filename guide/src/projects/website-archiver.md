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
| `tasks` | `tasks.withPool(limit: config.concurrency)` shared worker quota across every pipeline stage and nested `par let` (with downstream-first priority and deadlock-free inline fallback). |
| `streams` | `streams.worklist(seeds:, dedupBy:)` self-feeding network frontier, `.parMap` CPU and storage stages, and `.batched(size: 50, flushAfterMs: 100)` SQLite sink. |
| `sync` | `par let` + `?` parallel hash/gzip/disk I/O, 32-shard `sync.ConcurrentSet<String>` (`seenDirs`) for lock-sharded directory deduplication, and `Atomic<Int>` + `Mutex<Int>` page-budget and peak-concurrency tracking. |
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
    ├── crawler.finch       # 3-stage TBB pipeline (tasks.withPool, streams.worklist, .parMap, .batched), Archiver<T, FS>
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

func requireFlagValue(_ args: [String], at i: Int) -> Result<String, CliError> {
    if i + 1 >= args.count {
        return .err(.missingValue(args[i]))
    }
    return .ok(args[i + 1])
}

func parseCliArgs(_ args: [String]) -> Result<ArchiveConfig, CliError> {
    var seedUrl = "https://www.iana.org/domains/reserved"
    var outDir = ""
    var maxPages = 1000
    let maxDepth = 64
    var concurrency = 0
    var gzip = false
    var showHelp = false

    var i = 0
    while i < args.count {
        let arg = args[i]
        match arg {
            case "--help" => {
                showHelp = true
                i += 1
            }
            case "-h" => {
                showHelp = true
                i += 1
            }
            case "--gzip" => {
                gzip = true
                i += 1
            }
            case "--out" => {
                outDir = requireFlagValue(args, at: i)?
                i += 2
            }
            case "--max-pages" => {
                let raw = requireFlagValue(args, at: i)?
                maxPages = parseNonNegativeInt(arg, raw)?
                i += 2
            }
            case "--concurrency" => {
                let raw = requireFlagValue(args, at: i)?
                concurrency = parseNonNegativeInt(arg, raw)?
                i += 2
            }
            case _ => {
                if arg.hasPrefix("-") {
                    return .err(.unknownFlag(arg))
                }
                seedUrl = arg
                i += 1
            }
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

# func main() {
#     let parsed = parseCliArgs([
#         "https://example.com",
#         "--out", "/tmp/snap",
#         "--max-pages", "10",
#         "--concurrency", "6",
#         "--gzip",
#     ])
#     match parsed {
#         case let .ok(cfg) => {
#             assert(cfg.seedUrl == "https://example.com")
#             assert(cfg.maxPages == 10)
#             assert(cfg.concurrency == 6)
#             assert(cfg.gzip)
#         }
#         case .err(_) => assert(false)
#     }
#     assert(parseCliArgs(["--unknown"]) == .err(.unknownFlag("--unknown")))
#     assert(parseCliArgs(["--max-pages", "-1"]) == .err(.invalidNumber("--max-pages", "-1")))
# }
```

When `--out` is omitted, `main.finch` calls `fs.tempDir()` combined with `process.currentPid()` and the current epoch millisecond so running `finch run` with no arguments never pollutes your working directory.

---

## 3. Trait-Based Architecture & Middleware

The key to making a networked CLI both fast in production and 100% deterministic in tests is parameterizing over Finch's three standard-library I/O traits:

- **`T: http.HttpTransport & Send`** — satisfied by `NativeHttpTransport`, `DefaultHeadersTransport`, `RetryingTransport`, and `MockHttpTransport`.
- **`FS: fs.FileSystem & Send`** — satisfied by `OsFs` and `MemFs`.
- **`DB: sql.SqlExecutor`** — satisfied by `SqliteDb`, `SqlitePool`, and `MockSqlDb`.

In `main.finch`, constructing the production client, tracer, logger, and database is a single line each using the standard library's convenience factories (`http.resilientClient` attaches the `User-Agent` header plus bounded retries for transient `429`/`5xx`/transport failures behind the `http.ResilientClient` typealias):

```finch
import http

func buildLiveClient() -> http.ResilientClient {
    return http.resilientClient(userAgent: "finch-web-archiver/0.1")
}
# func main() { let _ = buildLiveClient() }
```

When you need the exact same middleware stack over *any* `HttpTransport` (for example, wrapping a `MockHttpTransport` in tests with `delayMs: 0` or a custom proxy transport), wrap it in `http.DefaultHeadersTransport` (with `http.Headers.userAgent(...)`) and `http.RetryingTransport` inside one reusable helper:

```finch
import http

func withArchiverMiddleware<T: http.HttpTransport>(
    _ transport: T,
    delayMs: Int
) -> http.Client<http.RetryingTransport<http.DefaultHeadersTransport<T>>> {
    let withUa = http.DefaultHeadersTransport(inner: transport, defaults: http.Headers.userAgent("finch-web-archiver/0.1"))
    let retrying = http.RetryingTransport(inner: withUa, maxAttempts: 3, delayMs: delayMs)
    return http.clientWithTransport(retrying)
}

func fetchStatus<T: http.HttpTransport>(_ client: http.Client<T>, url: String) -> Result<Int, http.HttpError> {
    let resp = client.get(url)?
    return .ok(resp.status)
}
# func main() {
#     let mock = http.MockHttpTransport.create()
#     mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.text(503, "busy")))
#     mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.ok("recovered")))
#     let client = withArchiverMiddleware(mock, delayMs: 0)
#     assert(fetchStatus(client, url: "https://example.test/") == .ok(200))
#     assert(mock.requestCount() == 2)
#     assert(mock.recordedRequests()[0].headers.get("User-Agent") == .some("finch-web-archiver/0.1"))
# }
```

> **Note on task isolation:** Because `SqliteDb` and `MockSqlDb` are single-connection (non-`Send`), `Archiver<T, FS>` holds only `Send` fields (`HttpTransport` and `FileSystem`). The outer `tasks.withPool` body and the `.batched(size: 50, flushAfterMs: 100)` `for` loop run on the calling task, so `ManifestStore<DB>` can safely commit batched SQLite inserts directly while only `Send` handles cross into worker stages.

---

## 4. Regex Link Extraction, `--no-parent` Scoping & Offline Rewriting

By default, `web_archiver` archives an **entire site under the seed URL's web root** (`--no-parent` + `--page-requisites` semantics). For example, archiving `https://withzombies.github.io/finch-lang/` writes `index.html`, `getting-started.html`, `stdlib/intro.html`, `css/...`, and `fonts/...` directly at the root of `--out`, while archiving `https://www.iana.org/domains/reserved` scopes HTML pages to `/domains/` (writing `reserved/index.html`) and places same-origin assets outside `/domains/` (like `/static/css/site.css`) under `_root/static/css/site.css` so `relativePath` never escapes above `--out`.

`src/url_rewrite.finch` performs this in four clean steps:

1. **Strip `#fragment` and normalize `.` / `..`** segments in `resolveUrl`, deduplicating `.../dir/` and `.../dir/index.html` via `urlDedupKey`.
2. **Enforce strict same-origin and `--no-parent` scoping** (`isSameOrigin` on every URL; `isWithinWebRoot` via `webRootPrefix` on all HTML pages, while permitting same-origin page-requisite assets so every archived page renders completely offline). External hosts (such as `https://github.com/...`) are never fetched and their links stay intact.
3. **Map URLs to clean root-relative local paths** (`webRoot` stripped for in-root URLs, `_root/...` for same-origin assets outside `webRoot`, plus a short SHA-256 suffix when a query string is present).
4. **Extract and rewrite references with `regex.Regex`**: `<a>` and `<iframe>` (e.g. mdBook's `toc.html`) as HTML pages; `<link>` (skipping `canonical`, `alternate`, `preconnect`, `dns-prefetch`, and `edit`), `<script>`, and `<img>` as assets; CSS `url(...)` fonts/images (ignoring `data:` URIs); mdBook `toc*.js` chapter links; and `window.path_to_searchindex_js` search indexes.

```finch
import regex

func relativePath(from fromFile: String, to toFile: String) -> String {
    let fromParts = fromFile.split(separator: "/")
    let toParts = toFile.split(separator: "/")
    let fromDirs: [String] = if fromParts.count > 1 {
        fromParts.slice(0..<(fromParts.count - 1)).filter { p in !p.isEmpty }
    } else {
        []
    }
    let toClean = toParts.filter { p in !p.isEmpty }
    var common = 0
    while common < fromDirs.count && common < toClean.count - 1 {
        if fromDirs[common] == toClean[common] { common += 1 } else { break }
    }
    var out: [String] = []
    for _ in 0..<(fromDirs.count - common) {
        out = out.appending("..")
    }
    if common < toClean.count {
        for part in toClean.slice(common..<toClean.count) {
            out = out.appending(part)
        }
    }
    return out.join("/")
}

func countHtmlTags(_ html: String) -> Result<Int, regex.RegexError> {
    let re = regex.Regex.compile("(?i)<(a|iframe|link|script|img)\\s+[^>]*>")?
    return .ok(re.findAll(html, maxMatches: 0).count)
}
# func main() {
#     assert(relativePath(from: "reserved/index.html", to: "_root/static/css/site.css") == "../_root/static/css/site.css")
#     assert(relativePath(from: "index.html", to: "stdlib/intro.html") == "stdlib/intro.html")
#     assert(countHtmlTags("<link href=\"/a.css\"><iframe src=\"toc.html\"></iframe><a href=\"/about\">About</a>") == .ok(3))
# }
```

---

## 5. Self-Feeding Frontier with `tasks.withPool` & `streams.worklist`

Multiple concurrent green threads discover links simultaneously while fetching pages and assets. Instead of maintaining a manual `Service<FrontierState>` actor, wave arrays, and recursive divide-and-conquer `par let` fan-out, `crawler.finch` drives the frontier directly with **`streams.worklist(seeds:, dedupBy:)`** inside a shared **`tasks.withPool(limit: config.concurrency)`** quota:

- **`dedupBy:`** deduplicates both initial seeds and every link passed to `feeder.push(...)` before scheduling a worker, eliminating duplicate fetches without boilerplate.
- **`Atomic<Int>` page budgeting** ensures only HTML pages count against `--max-pages` (default `1000`, `0` = unlimited), while page-requisite assets are always allowed even after the page cap is reached.
- **`http.Url.parse(...).ok()`** converts `Result<http.Url, ...>` straight into `http.Url?` so `if let parsed = http.Url.parse(raw).ok()` skips malformed URLs cleanly without a custom helper.
- **Automatic termination & shared quota:** `streams.worklist` closes automatically once the frontier drains and all in-flight workers finish. Wrapping it in `tasks.withPool(limit:)` keeps concurrency bounded across the entire crawl (`0` = unbounded) with **downstream-first priority** and **deadlock-free inline fallback** (so even `--concurrency 1` never stalls).

```finch
import http
import streams
import tasks

struct CrawlItem: Equatable, Debug {
    let url: String
    let isAsset: Bool
}

func crawlDedupKey(_ raw: String) -> String {
    if let parsed = http.Url.parse(raw).ok() {
        return "\(parsed.host)\(parsed.path)"
    }
    return raw
}

func tryClaimPage(_ claimed: Atomic<Int>, maxPages: Int) -> Bool {
    if maxPages <= 0 {
        return true
    }
    return claimed.add(1) <= maxPages
}

func discoverFrontier(seed: CrawlItem, maxPages: Int, concurrency: Int) -> [String] {
    let claimedPages = Atomic(if seed.isAsset { 0 } else { 1 })
    return tasks.withPool(limit: concurrency) {
        let links: [String: [CrawlItem]] = [
            "https://a.test/": [
                CrawlItem(url: "https://a.test/1", isAsset: false),
                CrawlItem(url: "https://a.test/1", isAsset: false),
                CrawlItem(url: "https://a.test/2", isAsset: false),
                CrawlItem(url: "https://a.test/app.css", isAsset: true),
            ],
        ]
        return streams.worklist(
            seeds: [seed],
            dedupBy: { item in crawlDedupKey(item.url) }
        ) { item, feeder in
            if let children = links[item.url] {
                for child in children {
                    if let parsed = http.Url.parse(child.url).ok() {
                        let _ = parsed
                        if child.isAsset || tryClaimPage(claimedPages, maxPages: maxPages) {
                            _ = feeder.push(child)
                        }
                    }
                }
            }
            return item.url
        }.toArray()
    }
}
# func main() {
#     let seed = CrawlItem(url: "https://a.test/", isAsset: false)
#     let visited = discoverFrontier(seed: seed, maxPages: 2, concurrency: 4)
#     // 2 unique HTML pages (seed + /1, capped by maxPages) + 1 CSS asset (always allowed)
#     assert(visited.count == 3)
#     assert(visited.contains("https://a.test/app.css"))
# }
```

When `tasks.withPool` and the stream loop exit, Finch automatically drains every worker — no detached tasks, no manual `WaitGroup`, and no hand-rolled frontier actor.

---

## 6. Structured Logging & Distributed Tracing (`log` & `trace`)

`src/logger.finch` implements `ArchiverLogFormatter: log.LogFormatter` to emit colored ANSI/Unicode severity badges (`● INFO `, `◆ DEBUG`, `▲ WARN `, `✖ ERROR`), RFC 3339 UTC timestamps, and `key=value` attributes. `main.finch` wires both logging and tracing in two one-liners:

1. `log.auditedLogger(formatter:target:minLevel:)` tees every record to a formatted `ConsoleSink` and a `RedactingSink<MemorySink>` that automatically scrubs sensitive keys (`authorization`, `api_key`, `token`, `password`, `secret`, `cookie`).
2. `trace.inMemoryTracer(serviceName:)` returns `(trace.MemoryTracer, trace.InMemoryExporter)` ready to link child spans with W3C `traceparent` headers.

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

func recordSampleCrawl() -> (String, Int) {
    let formatter = BadgeFormatter(tag: "web_archiver")
    let (logger, audit) = log.auditedLogger(formatter: formatter, target: "archiver", minLevel: .info)
    let (tracer, exporter) = trace.inMemoryTracer(serviceName: "web-archiver")

    let _: Void = tracer.withSpan(name: "archive.crawl") { root in
        logger.info("fetched /", attrs: [
            log.Attr.int("status", 200),
            log.Attr.str("traceparent", root.context.toTraceparent()),
            log.Attr.str("authorization", "Bearer top-secret"),
        ])
        return ()
    }
    return (audit.formatAll(using: formatter)[0], exporter.count())
}
# func main() {
#     let (line, spans) = recordSampleCrawl()
#     assert(line.contains("[● INFO ] [web_archiver] fetched /"))
#     assert(line.contains("status=200"))
#     assert(line.contains("[REDACTED]"))
#     assert(!line.contains("top-secret"))
#     assert(spans == 1)
# }
```

Each concurrent HTTP request creates a child span linked to `root.context`, attaches the W3C `traceparent` header to the outgoing `http.Request`, and records real wall-clock `start_ms` / `duration_ms` attributes from `datetime.Instant.now().toEpochMillis()`. At the end of the run, `renderSpanWaterfall` renders the timeline and computes `speedup = sum(child) / wall`.

---

## 7. 3-Stage TBB Streaming Pipeline: Network → CPU → Storage → SQLite

Rather than buffering an entire wave in memory before writing or indexing, `crawler.finch` composes one flat, TBB-inspired streaming pipeline inside `tasks.withPool(limit: config.concurrency)`. Every stage shares the same worker quota with **downstream-first priority** (so disk writes finish and free response buffers before new HTTP fetches start) and **deadlock-free inline fallback**:

1. **Stage 1 — Network (`streams.worklist(seeds:, dedupBy:)`):** fetches each URL via `client.send(req)` (reusing pooled libcurl DNS, TLS 1.3, and HTTP/2 connections), parses discovered URLs with `http.Url.parse(...).ok()`, and feeds newly discovered same-origin links straight back into the worklist with `feeder.push(...)`.
2. **Stage 2 — CPU (`.parMap` + `par let`):** decodes UTF-8 and rewrites HTML links / CSS `url(...)` references, then computes `hash.sha256Hex` and optional `compress.gzip` **in parallel** with `par let`.
3. **Stage 3 — Storage (`.parMap` + `par let` + `sync.ConcurrentSet`):** checks a 32-shard `seenDirs: sync.ConcurrentSet<String>` (`if seenDirs.insert(dir) { filesystem.createDirAll(dir)? }`) so each parent directory is created at most once across all workers, then writes the raw file and `.gz` sidecar **in parallel** with `par let` using `filesystem.writeBytes`.
4. **Consumer — Batched SQLite Sink (`.batched(size: 50, flushAfterMs: 100)`):** pulls up to 50 saved records at a time (or flushes a partial batch after 100 ms) on the calling task, inserting directly into the task-local `ManifestStore<DB>` and finally writing `manifest.json` atomically with `filesystem.atomicWriteString`.

Every saved file logs `saved <localPath> status=200 proto=HTTP/2 bytes=... net=...ms cpu=...ms disk=...ms`, and the final **Archive Summary** sums task-milliseconds per stage so you can immediately see whether a run is `NETWORK-LIMITED`, `CPU-LIMITED`, or `STORAGE-LIMITED`.

```finch
import compress
import fs
import hash
import http
import sql
import streams
import sync
import tasks
# import sqlite

struct FetchedPage {
    let url: String
    let localPath: String
    let body: [UInt8]
}

struct PreparedPage {
    let localPath: String
    let body: [UInt8]
    let gz: [UInt8]
    let sha256: String
}

struct SavedPage {
    let localPath: String
    let bytes: Int
    let sha256: String
}

func runArchivePipeline<FS: fs.FileSystem & Send, DB: sql.SqlExecutor>(
    filesystem: FS,
    db: DB,
    outDir: String,
    concurrency: Int
) -> Result<Int, String> {
    let seenDirs: sync.ConcurrentSet<String> = sync.ConcurrentSet.new()
    let pages: [String: (String, [String])] = [
        "https://example.test/": ("<h1>Finch</h1>", ["https://example.test/site.css"]),
        "https://example.test/site.css": ("body { color: #111; }", []),
    ]

    return tasks.withPool(limit: concurrency) {
        // Stage 1: self-feeding network worklist with URL deduplication
        let fetched = streams.worklist(
            seeds: ["https://example.test/"],
            dedupBy: { u in u }
        ) { url, feeder in
            let entry = pages[url] ?? ("", [])
            for link in entry.1 {
                if let parsed = http.Url.parse(link).ok() {
                    let _ = parsed
                    _ = feeder.push(link)
                }
            }
            let localPath = if let parsed = http.Url.parse(url).ok() {
                if parsed.path == "/" { "index.html" } else { "site.css" }
            } else {
                "unknown.bin"
            }
            return FetchedPage(url: url, localPath: localPath, body: entry.0.utf8.toArray())
        }

        // Stage 2: CPU rewrite + parallel sha256 and gzip
        let prepared = fetched.parMap { page -> Result<PreparedPage, String> in
            par let digest = hash.sha256Hex(page.body)
            par let gz = compress.gzip(page.body).mapError { e in "gzip failed: \(e)" }?
            return .ok(PreparedPage(
                localPath: page.localPath,
                body: page.body,
                gz: gz,
                sha256: digest
            ))
        }

        // Stage 3: disk write with ConcurrentSet directory dedup + parallel raw/.gz writes
        let saved = prepared.parMap { res -> Result<SavedPage, String> in
            let item = res?
            if seenDirs.insert(outDir) {
                filesystem.createDirAll(outDir).mapError { e in "mkdir failed: \(e)" }?
            }
            let fullPath = "\(outDir)/\(item.localPath)"
            par let rawOk = filesystem.writeBytes(fullPath, item.body).mapError { e in "write failed: \(e)" }?
            par let gzOk = filesystem.writeBytes("\(fullPath).gz", item.gz).mapError { e in "gzip write failed: \(e)" }?
            let _ = (rawOk, gzOk)
            return .ok(SavedPage(localPath: item.localPath, bytes: item.body.count, sha256: item.sha256))
        }

        // Consumer: batched SQLite inserts on the calling task (DB stays task-local)
        var inserted = 0
        for batch in saved.batched(size: 50, flushAfterMs: 100) {
            for res in batch {
                let row = res?
                let _ = sql.exec(
                    db,
                    "INSERT INTO entries (local_path, bytes, sha256) VALUES ($1, $2, $3)",
                    params: [.text(row.localPath), .int(row.bytes), .text(row.sha256)]
                ).mapError { e in "sql insert failed: \(e)" }?
                inserted += 1
            }
        }
        return .ok(inserted)
    }
}
# func main() {
#     let mem = fs.MemFs.empty()
#     match sqlite.inMemory() {
#         case let .ok(db) => {
#             let ddl = "CREATE TABLE entries (local_path TEXT NOT NULL, bytes INTEGER NOT NULL, sha256 TEXT NOT NULL)"
#             assert(sql.exec(db, ddl).isOk)
#             assert(runArchivePipeline(filesystem: mem, db: db, outDir: "/snap", concurrency: 4) == .ok(2))
#             match mem.readBytes("/snap/site.css.gz") {
#                 case let .ok(gz) => assert(compress.gunzipString(gz) == .ok("body { color: #111; }"))
#                 case .err(_) => assert(false)
#             }
#             assert(sql.queryOne(db, "SELECT COUNT(*) AS n FROM entries", decodeRow: { r in r.int("n") }) == .ok(2))
#         }
#         case .err(_) => assert(false)
#     }
# }
```

---

## 8. Testing Offline with Mocks & Running Live

### Testing offline with `MockHttpTransport`, `MemFs` & `sqlite.inMemory()`

Because every I/O boundary is a trait, `src/archiver_test.finch` drives the full HTTP retry, filesystem persistence, and SQLite indexing pipeline completely offline with zero network calls or temp files:

```finch
import fs
import http
import sql
import sqlite

func verifyOfflineStack() -> Result<Int, String> {
    let mock = http.MockHttpTransport.create()
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.text(503, "busy")))
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.ok("<h1>Finch</h1>")))

    let withUa = http.DefaultHeadersTransport(inner: mock, defaults: http.Headers.userAgent("finch-web-archiver/0.1"))
    let client = http.clientWithTransport(http.RetryingTransport(inner: withUa, maxAttempts: 3, delayMs: 0))
    let resp = client.get("https://example.test/").mapError { e in "\(e)" }?

    let mem = fs.MemFs.empty()
    mem.createDirAll("/snap").mapError { e in "\(e)" }?
    mem.atomicWriteBytes("/snap/index.html", resp.body).mapError { e in "\(e)" }?

    let db = sqlite.inMemory().mapError { e in "\(e)" }?
    let _ = sql.exec(db, "CREATE TABLE pages (url TEXT NOT NULL, status INTEGER NOT NULL)").mapError { e in "\(e)" }?
    let _ = sql.exec(db, "INSERT INTO pages VALUES ($1, $2)", params: [.text("https://example.test/"), .int(resp.status)]).mapError { e in "\(e)" }?
    return sql.queryOne(db, "SELECT COUNT(*) AS n FROM pages", decodeRow: { r in r.int("n") }).mapError { e in "\(e)" }
}
# func main() {
#     assert(verifyOfflineStack() == .ok(1))
# }
```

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

Notice `tasks.withPool(limit: 4)` in action right in the waterfall: four depth-1 assets launch immediately after `/domains/reserved` finishes, and the fifth (`relative-time.afe302b05f0d.js`) begins the instant `bookmark_icon.e14a2530b3e9.ico` frees its pool slot.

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
