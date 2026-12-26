# Project: Building a Concurrent Website Archiver

The `web_archiver` command downloads a site over HTTP or HTTPS,
rewrites links for offline reading, and records each download in SQLite
and JSON. Add `--gzip` to save a compressed copy beside each file. Large
binary assets flow directly into staged files. HTML and CSS stay in
memory long enough to rewrite their links.

## Follow one link through the crawler

Start with the tiny site in `examples/web_archiver/src/archiver_test.finch`.
Run it from the repository root without a network connection.

```sh
finch test --manifest-path examples/web_archiver/finch.toml testArchiverEndToEndOfflineWithMemFsAndMocks
```

The home page links to `/about` twice, loads a stylesheet and links to
another site. The About page links home and to `/too-deep`. With the
depth limit set to one, how many requests should you see?

1. In `crawler.finch`, `runArchiver` starts a trace for the whole crawl
   and gives `crawl` just the home page. The worklist can grow while
   workers are reading it.
2. In `url_rewrite.finch`, `resolveSameOrigin` turns `/about` into
   `https://example.test/about`. In `frontier.finch`, `Frontier.admit`
   reserves `about/index.html` for its first occurrence. Both links can
   use that path. The worker queues just one job in `stages.finch`.
3. While a worker downloads About, another can rewrite the home page.
   The home page points to `about/index.html`. From inside that folder,
   the link home becomes `../index.html`. The external link stays as it
   was. The crawler already knows the home page, so About can link back
   even though the depth limit rules out a fresh download of `/too-deep`.
4. The test checks **three requests** and **four spans**. Each request
   has its own timed span. The fourth measures the entire crawl. All four
   share a trace ID, which `tasks.Scoped` also makes available to the
   workers' logger. Use that ID to find related messages even when
   several workers finish out of order.

As an exercise, predict which extra request the crawler would make if
you raised `maxDepth` to `2`. Look for the matching `mockHttp.onGet` in
the test.

## Which parts should take turns?

Imagine that two workers discover the same page while one slot remains.
They can both parse the HTML and resolve links at once. But if both
check the page count and then reserve a path separately, they could
both spend the last slot.

The archiver uses [three kinds of types](../choosing-a-type.md) to
separate the work.

| Type | What workers share | Why it fits |
| --- | --- | --- |
| `struct PlannedFetch` | Each worker receives a value with a URL, depth and local path. | A worker can read its job without consulting the queue again. |
| `class CrawlContext` | Workers hold references to the same client, output directory and counters. | A worker waiting on a response leaves other workers free to start their requests. |
| `actor Frontier` | All workers ask the same actor for admission. | The actor checks the page count and records new paths in one turn. |

Notice the `let` fields in `CrawlContext`. The workers all use the same
counter, even though its value changes. An `Atomic<Int>` counts active
fetches. A `Mutex<Int>` protects the comparison and update of the peak.
The lock is released before the worker starts a request.

If `fetchStage` ran on the actor, one slow download would hold the
actor's turn. The green thread could park and free its worker thread,
but no other caller could enter the actor until that turn ended.
Instead, `Frontier.admit` returns a `Discovery` value. The worker queues
new jobs and rewrites its page after the turn ends.

## Standard library modules

| Module | Role in `web_archiver` |
| :--- | :--- |
| `cli` & `process` | Declarative `cli.Command` / `Opt` / `Flag` / `Arg` parser (`parseArgs`, `parseProcess`, `helpText`) plus `process.currentPid()` for default output paths. |
| `uri` | Resolve URL references with `uri.parse`, `base.resolveHttp` and `isSameOrigin`. |
| [`path`](../stdlib/path.md) | Split local names with `path.parse`. Insert a query hash before the last extension, then use `path.join` and `path.relative` to rewrite the referring page. |
| `http` | `Client<T>` streams with `GreenHttp1Transport` over HTTP/1.1 or with `MockHttpTransport` offline. Header and retry middleware wrap either transport. |
| [`fs`](../stdlib/fs-and-process.md) | Open one `fs.Root` for all page, sidecar and JSON writes. `OsFs` and `MemFs` use the same interface. |
| `sql` & `sqlite` | Database-agnostic `SqlExecutor` (`ManifestStore<DB>`), `sql.execBatch`, synthesized `Decode` (`queryOneDecoded`/`queryAllDecoded`), `SqliteDb`, and `MockSqlDb`. |
| `regex` | Linear-time extraction of `<a>`, `<iframe>`, `<link>`, `<script>`, `<img>`, CSS `url(...)`, `toc*.js`, and `window.path_to_searchindex_js` references. |
| `tasks` | `tasks.withPool(limit: config.concurrency)` shares one worker limit across pipeline stages and nested `par let` calls. |
| `streams` | `streams.worklist(seeds:, dedupBy:)` self-feeding network frontier, `.tryParMap` CPU and storage stages, and `.batched(size: 50, flushAfter: time.Duration.milliseconds(100))` SQLite sink. |
| `sync` | `Atomic<Int>` and `Mutex<Int>` track active and peak fetches. |
| `hash` & `compress` | Stream a binary asset into `Sha256.streaming()` and `compress.gzipWriter`. Hash rewritten pages after editing their links. |
| `datetime` & `json` | Physical UTC wall-clock timestamps (`Instant.now().toRfc3339()` / `.toEpochMillis()`) and direct synthesized `json.encode(manifest)`. |
| `fmt` & `term` | Format sizes and durations with `fmt.bytes` and `fmt.duration`. Render logs and timing charts with `term.badgeSpan`, `term.LineBuilder` and `term.bar`. |
| `log` & `trace` | Custom `LogFormatter`, `FanoutSink`, `Attr.secret`, `InMemoryExporter`, W3C `traceparent`, and span waterfall rendering. |

The complete, runnable package lives in `examples/web_archiver/`, alongside a compact standalone companion script (`examples/doh_dns_racer.finch`) that races Cloudflare and Google DNS-over-HTTPS resolvers with `par let`.

---

## 1. Package Layout

The `src/` directory defines one module. The `CrawlContext` class is
declared in `crawler.finch`. Its `impl` blocks can live in several files
in that same directory.

```text
examples/web_archiver/
├── README.md
├── finch.toml
└── src/
    ├── main.finch             # Real HTTP, disk, SQLite and shutdown
    ├── cli.finch              # Flags and seed URL validation
    ├── crawler.finch          # runArchiver, CrawlContext and the batch loop
    ├── stages.finch           # Download, rewrite and save
    ├── frontier.finch         # Link planning and the Frontier actor
    ├── url_rewrite.finch      # URL resolution, extraction and rewriting
    ├── storage.finch          # Stream files, publish them and recover
    ├── manifest.finch         # SQLite rows and JSON records
    ├── logger.finch           # ArchiverLogFormatter and trace waterfall
    ├── archiver_tests.finch   # Offline crawls and competing workers
    ├── url_rewrite_tests.finch # CLI options, paths and links
    ├── storage_tests.finch    # Interrupted downloads and recovery
    └── report_tests.finch     # Logs, traces and SQL
```

The manifest `finch.toml` needs only the package name and version. All
the modules come from Finch's standard library.

```toml
[package]
name = "web_archiver"
version = "0.1.0"
```

---

## 2. Parsing CLI Flags (`cli` & `uri`)

The crawler receives an immutable `ArchiveConfig` value. In `cli.finch`,
`cli.Command` declares the arguments and generates the help text.
`parseProcess()` reads the command line, and `parseArgs(_:)` takes a list
of strings so a test can call the parser directly. This example keeps
the library's error type. The full project maps errors to its own
`CliError` so it can customize the messages.

```finch
import cli
import uri

struct ArchiveConfig: Equatable, Debug {
    let seedUrl: String
    let outDir: String
    let maxPages: Int
    let maxDepth: Int
    let concurrency: Int
    let gzip: Bool
    let showHelp: Bool
}

func archiverCommand() -> cli.Command {
    cli.Command.new("web_archiver")
        .about("Snapshot a website concurrently with offline link rewriting")
        .arg(cli.Arg.optional("url", default: "https://www.iana.org/domains/reserved", help: "Seed URL to archive"))
        .option(cli.Opt.string("out", valueName: "DIR", help: "Output directory"))
        .option(cli.Opt.int("max-pages", default: 1000, nonNegative: true, help: "Max HTML pages (0 = unlimited)"))
        .option(cli.Opt.int("max-depth", default: 64, nonNegative: true, help: "Maximum crawl depth"))
        .option(cli.Opt.int("concurrency", default: 0, nonNegative: true, help: "Worker limit (0 = unbounded)"))
        .flag(cli.Flag.bool("gzip", help: "Write .gz companion files"))
}

func parseCliArgs(_ args: [String]) -> Result<ArchiveConfig, cli.CliError> {
    let m = archiverCommand().parseArgs(args)?
    let seedUrl = m.arg("url")
    if !m.helpRequested {
        let parsed = uri.parse(seedUrl).mapError { e in
            cli.CliError.validation(f"invalid seed URL '{seedUrl}': {e}")
        }?
        guard parsed.isHttp() && !parsed.host.isEmpty else {
            return .err(.validation("expected an HTTP or HTTPS URL with a host"))
        }
    }
    return .ok(ArchiveConfig(
        seedUrl: seedUrl,
        outDir: m.string("out"),
        maxPages: m.int("max-pages"),
        maxDepth: m.int("max-depth"),
        concurrency: m.int("concurrency"),
        gzip: m.bool("gzip"),
        showHelp: m.helpRequested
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
#             assert(cfg.outDir == "/tmp/snap")
#             assert(cfg.maxPages == 10)
#             assert(cfg.concurrency == 6)
#             assert(cfg.gzip)
#             assert(!cfg.showHelp)
#         }
#         case .err(_) => assert(false)
#     }
#     assert(parseCliArgs(["--unknown"]) == .err(.unknownOption("--unknown")))
#     assert(parseCliArgs(["--max-pages", "-1"]) == .err(.invalidValue("--max-pages", "-1", "the number is negative")))
#     assert(parseCliArgs(["not-a-url"]).isErr)
#     match parseCliArgs(["--help"]) {
#         case let .ok(cfg) => assert(cfg.showHelp)
#         case .err(_) => assert(false)
#     }
# }
```

When `--out` is omitted, `main.finch` calls `fs.tempDir()` combined with `process.currentPid()` and the current epoch millisecond so running `finch run` with no arguments never pollutes your working directory.

---

## 3. Trait-Based Architecture & Middleware

The CLI and tests call the same `runArchiver` with different arguments.
Three trait bounds describe the I/O operations it needs.

| Bound | CLI | Offline tests |
| --- | --- | --- |
| `T: http.StreamingTransport & Send` | `GreenHttp1Transport` reads a response in chunks. | `MockHttpTransport` returns scripted responses. |
| `FS: fs.FileSystem & fs.RootOpener` | `OsFs` opens a real output directory. | `MemFs` keeps the archive in memory. |
| `DB: sql.SqlExecutor` | `SqliteDb` writes to `manifest.sqlite`. | `sqlite.inMemory()` runs SQLite in memory. `MockSqlDb` checks individual queries. |

Why is there no `Send` bound on `DB`? Only the loop in
`CrawlContext.crawl` calls `store.insertBatch`. Workers share the
`CrawlContext`, which contains an HTTP client and an open `fs.Root`.
The `ManifestStore<DB>` stays with the calling task. This lets the same
code accept a shareable `SqliteDb` or a task-local `MockSqlDb`.

The CLI uses the green-thread HTTP client with a user agent and bounded retries.
Each request can return its headers before the body finishes downloading.

```finch
import http

func main() {
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
        .withUserAgent("finch-web-archiver/0.1")
        .withRetries()
    let _ = client
}
```

Each method returns a client with another transport wrapped around the
previous one. The type of the result makes the nesting visible. This
helper lets the test set the retry delay to zero and check that a
temporary failure causes a second request.

```finch
import http
import time

func withArchiverMiddleware<T: http.HttpTransport>(
    _ transport: T,
    delay: time.Duration
) -> http.Client<http.RetryingTransport<http.DefaultHeadersTransport<T>>> {
    return http.clientWithTransport(transport)
        .withUserAgent("finch-web-archiver/0.1")
        .withRetries(maxAttempts: 3, delay: delay)
}

func fetchStatus<T: http.HttpTransport>(_ client: http.Client<T>, url: String) -> Result<Int, http.HttpError> {
    let resp = client.get(url)?
    return .ok(resp.status)
}
# func main() {
#     let mock = http.MockHttpTransport.create()
#     mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.text(503, "busy")))
#     mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.ok("recovered")))
#     let client = withArchiverMiddleware(mock, delay: time.Duration.zero)
#     assert(fetchStatus(client, url: "https://example.test/") == .ok(200))
#     assert(mock.requestCount() == 2)
#     assert(mock.recordedRequests()[0].headers.get("User-Agent") == .some("finch-web-archiver/0.1"))
# }
```

---

## 4. Resolving URLs and rewriting links

Start at `https://www.iana.org/domains/reserved`. The crawler treats
`/domains/` as the root for pages and saves the seed in
`reserved/index.html`. Where should a link to `/static/css/site.css`
go? The stylesheet is outside the page root but still on the same site.

1. In `url_rewrite.finch`, the extractor finds the stylesheet reference.
   `resolveSameOrigin` resolves it against the current page and checks
   the scheme, host and port. A link to another origin stays unchanged.
2. In `frontier.finch`, `candidate` checks the root and depth limits
   for pages. Assets can come from anywhere on that origin.
3. `localPathForUrl` puts the stylesheet at `_root/static/css/site.css`
   under the output directory. A query string adds a short hash to the
   filename to distinguish variants.
4. After admission, `rewriteHtmlLinks` replaces the link in the seed
   with `../_root/static/css/site.css`. The browser can now find it
   relative to the saved page.

The extractor recognizes links in HTML, CSS `url(...)` references and
mdBook's table of contents and search index. It does not run JavaScript.
The example below maps paths for a crawl rooted at `/` without query
strings. The project's `localPathForUrl` also handles narrower roots,
query strings and assets with no file extension.

```finch
import regex
import strings
import uri

func resolveSameOrigin(_ rawHref: String, against baseUrl: String) -> uri.Uri? {
    guard let base = uri.parse(baseUrl).ok() else {
        return nil
    }
    guard let target = base.resolveHttp(rawHref) else {
        return nil
    }
    guard base.isSameOrigin(target) else {
        return nil
    }
    return .some(target)
}

func webRootPrefix(_ seed: uri.Uri) -> String {
    let normalized = uri.normalizePath(seed.path)
    if normalized.isEmpty { return "/" }
    if normalized.hasSuffix("/") {
        return normalized
    }
    let parts = normalized.split(separator: "/").filter { part in !part.isEmpty }
    if parts.count == 1 && uri.fileExtension(normalized) == nil {
        return f"{normalized}/"
    }
    let parent = uri.parentPath(normalized)
    if parent == "/" {
        return "/"
    }
    return f"{parent}/"
}

func localPathFor(_ url: String) -> String {
    guard let parsed = uri.parse(url).ok() else {
        return "unknown.bin"
    }
    let relative = strings.trimPrefix(uri.normalizePath(parsed.path), prefix: "/")
    if relative.isEmpty || relative.hasSuffix("/") { return relative + "index.html" }
    if uri.fileExtension(relative) == nil { return f"{relative}/index.html" }
    return relative
}

func countHtmlTags(_ html: String) -> Result<Int, regex.RegexError> {
    let re = regex.Regex.compile("(?i)<(a|iframe|link|script|img)\\s+[^>]*>")?
    return .ok(re.findAll(html, maxMatches: 0).count)
}
# func main() {
#     let base = "https://example.com/domains/reserved"
#     if let seed = uri.parse(base).ok() {
#         assert(webRootPrefix(seed) == "/domains/")
#     }
#     if let docs = uri.parse("https://example.com/docs").ok() {
#         precondition(webRootPrefix(docs) == "/docs/")
#     }
#     assert(resolveSameOrigin("../static/site.css#v1", against: base) == uri.parse("https://example.com/static/site.css").ok())
#     assert(resolveSameOrigin("https://github.com/other", against: base) == nil)
#     assert(resolveSameOrigin("mailto:hi@example.com", against: base) == nil)
#     assert(localPathFor("https://example.com/") == "index.html")
#     precondition(localPathFor("https://example.com/a/../b.css") == "b.css")
#     precondition(localPathFor("https://example.com/domains/reserved") == "domains/reserved/index.html")
#     precondition(localPathFor("https://example.com/docs/") == "docs/index.html")
#     assert(localPathFor("not-a-url") == "unknown.bin")
#     assert(uri.parentPath("/snap/static/site.css") == "/snap/static")
#     assert(uri.fileExtension("/snap/static/site.css") == .some("css"))
#     assert(uri.relativePath(from: "reserved/index.html", to: "_root/static/css/site.css") == "../_root/static/css/site.css")
#     assert(uri.relativePath(from: "index.html", to: "stdlib/intro.html") == "stdlib/intro.html")
#     assert(countHtmlTags("<link href=\"/a.css\"><iframe src=\"toc.html\"></iframe><a href=\"/about\">About</a>") == .ok(3))
# }
```

---

## 5. Self-Feeding Frontier with `tasks.withPool` & `streams.worklist`

Two pages can link to the same document using different URLs. Suppose
only one page slot remains and two workers discover `/docs/` and
`/docs/index.html`. Both pages need the same offline link. Only one
worker should schedule the download.

A `CrawlContext` class holds a `Frontier` actor. Workers parse URLs,
check the origin and calculate candidate paths concurrently. Each
worker submits the links from one document in a single call to `admit`.
Within that turn the actor checks the normalized key, checks the budget
and records the path together. The seed uses the first slot. Assets
cost no page slots and a zero limit allows unlimited pages.

Read `urlDedupKey` in `src/url_rewrite.finch` first. Here it is with
the admission code from `src/frontier.finch` and a two-worker test from
`src/archiver_test.finch`.

```finch
import strings

pub func urlDedupKey(_ canonicalUrl: String) -> String {
    if !canonicalUrl.contains("?") && canonicalUrl.hasSuffix("/index.html") {
        return f"{strings.trimSuffix(canonicalUrl, suffix: "/index.html")}/"
    }
    return canonicalUrl
}

struct FrontierItem {
    let url: String
    let depth: Int
    let isAsset: Bool
}

/// A nil path permits a lookup only. An existing link can still be rewritten.
struct Candidate {
    let item: FrontierItem
    let path: String?
}

/// The writer and every referring document use this same path.
struct PlannedFetch {
    let item: FrontierItem
    let localPath: String
}

struct Discovery {
    let toFetch: [PlannedFetch]
    let urlToLocal: [String: String]
}

actor Frontier {
    let maxPages: Int
    var pages: Int = 1  // The seed uses the first slot.
    var paths: [String: String]
}

impl Frontier {
    init(seed: String, path: String, maxPages: Int) {
        self.maxPages = maxPages
        self.paths = [urlDedupKey(seed): path]
    }

    func admit(_ candidates: [Candidate], rewrite: Bool) -> Discovery {
        var toFetch: [PlannedFetch] = []
        var urlToLocal: [String: String] = [:]

        for candidate in candidates {
            let item = candidate.item
            let key = urlDedupKey(item.url)
            if let known = self.paths[key] {
                if rewrite { urlToLocal[item.url] = known }
                continue
            }

            guard let path = candidate.path else { continue }
            if !item.isAsset {
                if self.maxPages > 0 && self.pages >= self.maxPages { continue }
                self.pages += 1
            }
            self.paths[key] = path
            toFetch = toFetch.appending(PlannedFetch(item: item, localPath: path))
            if rewrite { urlToLocal[item.url] = path }
        }
        return Discovery(toFetch: toFetch, urlToLocal: urlToLocal)
    }
}

func main() {
    let frontier = Frontier(seed: "https://site.test/", path: "index.html", maxPages: 2)
    let dir = FrontierItem(url: "https://site.test/docs/", depth: 1, isAsset: false)
    let index = FrontierItem(url: "https://site.test/docs/index.html", depth: 1, isAsset: false)
    let path = "docs/index.html"
    let a = Candidate(item: dir, path: .some(path))
    let b = Candidate(item: index, path: .some(path))

    par let first = frontier.admit([a], rewrite: true)
    par let second = frontier.admit([b], rewrite: true)

    let jobs = first.toFetch.appending(contentsOf: second.toFetch)
    precondition(jobs.count == 1)
    precondition(jobs[0].localPath == path)
    precondition(first.urlToLocal[dir.url] == .some(path))
    precondition(second.urlToLocal[index.url] == .some(path))
}
```

A candidate with `path: nil` can still look up a previously admitted URL.
For example, an HTML page at the depth limit can link back to a page the
archiver has already saved. The returned `urlToLocal` map contains the
path to use for the rewrite.

Now compare two different URLs. The seed uses the first page slot.
The test below gives the last one to either `/intro` or `/guide`, checks
that only the winning link gets rewritten and still admits `/logo.png`.

```sh
finch test --manifest-path examples/web_archiver/finch.toml testTwoPagesCompeteForOneSlot
```

### Follow the worklist to the database

Read `CrawlContext.crawl` in `src/crawler.finch` from the bottom up.
The `for` loop asks for batches. That pulls results through three
stages in `src/stages.finch` under a shared `tasks.withPool` limit.

1. `fetchStage` downloads one job from `streams.worklist`. For a text
   page, `fetchOnce` calls `plan` and pushes newly admitted jobs back
   through the feeder. A skipped job yields `nil`, which `compactMap`
   removes. A failure stays in the stream as a `Result`.
2. `prepareStage` rewrites HTML and CSS using the reserved paths.
   Two `par let` calls can hash and compress the same bytes concurrently.
3. `writeStage` saves the result and returns its `ArchivedEntry`.
   A binary download wrote its bytes during the fetch, so the last
   two stages pass its completed entry straight through.

The two `tryParMap` stages can finish jobs in a different order than
the crawler found them. The worklist finishes when it has no pending
jobs and no worker can add more. The loop writes the last partial batch
before returning.

---

## 6. Structured Logging, Formatting & Tracing (`fmt`, `term`, `log` & `trace`)

`src/logger.finch` builds each record with [terminal spans and lines](../stdlib/term.md#spans-lines-and-builders).
A severity badge, target and message keep their own styles. The logger
chooses color at stdout and escapes control characters before display.
The structured record remains available to the audit sink. Resource
rows use [terminal tables](../stdlib/fmt.md#joining--auto-sized-tables)
so wide characters in paths occupy the correct number of cells.

1. `log.FanoutSink` sends each record to the console and to a copy kept in
   memory. The example marks a made-up authorization value with
   `log.Attr.secret`. The value is dropped when the attribute is created,
   so neither sink can print it.
2. `trace.inMemoryTracer(serviceName:)` returns a tracer and an exporter.
   The tracer creates spans. The exporter keeps them for the final report.

```finch
import fmt
import log
import term
import trace

struct BadgeFormatter: Equatable, Debug {
    let tag: String
}

impl log.LogFormatter for BadgeFormatter {
    func format(_ record: log.LogRecord) -> String {
        let badge = match record.level {
            case .info => term.badgeSpan("● INFO ", color: .cyan)
            case .warn => term.badgeSpan("▲ WARN ", color: .yellow)
            case .error => term.badgeSpan("✖ ERROR", color: .red)
            case .debug => term.badgeSpan("◆ DEBUG", color: .magenta)
            case .trace => term.badgeSpan("· TRACE", color: .brightBlack)
        }
        let row = term.LineBuilder.new()
        row.append(span: badge)
        row.append(" ")
        row.append(f"[{self.tag}]", style: term.Style.new().dim())
        row.append(f" {record.message}")
        for attr in record.attrs { row.append(f" {attr.key}={attr.value}") }
        return row.build().render(mode: .auto, to: .stdout)
    }
}

func formatSummaryLine(path: String, totalBytes: Int, childMs: Int, wallMs: Int) -> String {
    let label = term.Line.from([term.Span.text(path, style: term.Style.new().bold())])
    let row = term.LineBuilder.new()
    row.append(line: label.truncated(to: 12).paddedRight(to: 12))
    row.append(f" {fmt.bytes(totalBytes):>8}  |")
    row.append(span: term.barSpan(startCol: 1, spanCols: 4, width: 8, style: term.Style.new().dim()))
    row.append(f"|  {fmt.ratio(childMs, wallMs)}x")
    return row.build().plain()
}

func recordSampleCrawl() -> (String, Int) {
    let formatter = BadgeFormatter(tag: "web_archiver")
    let audit = log.MemorySink.create()
    let sink = log.FanoutSink(first: log.ConsoleSink(formatter: formatter), second: audit)
    let logger = log.makeLogger(sink: sink, target: "archiver")
    let (tracer, exporter) = trace.inMemoryTracer(serviceName: "web-archiver")

    let _: Void = tracer.withSpan(name: "archive.crawl") { root in
        logger.info("fetched /", attrs: [
            log.Attr.int("status", 200),
            log.Attr.str("traceparent", root.context.toTraceparent()),
            log.Attr.secret("authorization", "Bearer top-secret"),
        ])
        return ()
    }
    let first = audit.formatAll(using: formatter)[0]
    return (term.stripAnsi(first), exporter.count())
}
# func main() {
#     let (line, spans) = recordSampleCrawl()
#     assert(line.contains("[● INFO ] [web_archiver] fetched /"))
#     assert(line.contains("status=200"))
#     assert(line.contains("[REDACTED]"))
#     assert(!line.contains("top-secret"))
#     assert(spans == 1)
#     let summary = formatSummaryLine(path: "index.html", totalBytes: 1536, childMs: 597, wallMs: 268)
#     assert(summary.contains("1.5 KB"))
#     assert(summary.contains("|·████···|"))
#     assert(summary.contains("2.23x"))
# }
```

The root span binds its context to the current task. Download workers
read `tracer.currentContext()` to link each HTTP span to the root and send
a W3C `traceparent` header. The logger reads the full `trace_id` from its
own `tasks.Scoped<[log.Attr]>` key. Neither ID needs to be passed through
the crawler's filesystem and database helpers. At the end of the run,
`renderSpanWaterfall` renders the timeline with `term.bar`.

### Draining on Control-C

`process.withSignalCancel([.interrupt, .terminate])` supplies the CLI with
a token. After cancellation the frontier stops scheduling new links and
workers skip downloads still in the queue. Active downloads can finish.
The writer drains completed pages and commits the last partial batch
outside cancellation. A failed SQLite insert still fails the command.

## 7. Manifests with Synthesized `Encode`/`Decode` & Batched SQL (`json` & `sql`)

Because Finch synthesizes `Encode` and `Decode` for structs containing `[T]` arrays, `[String: V]` maps, and `Float64`, and `sql` maps `snake_case` columns (plus `0`/`1` integers for `Bool`) straight into `Decode` types, `src/manifest.finch` needs **zero** handwritten JSON serialization or SQL row-decoding boilerplate:

```finch
import json
import sql
# import sqlite

pub struct ArchivedEntry: Equatable, Debug, Encode, Decode {
    pub let url: String
    pub let localPath: String
    pub let status: Int
    pub let bytes: Int
    pub let gzipped: Bool
}

pub struct ArchiveManifest: Equatable, Debug, Encode, Decode {
    pub let seedUrl: String
    pub let entries: [ArchivedEntry]
}

pub struct ManifestSummary: Equatable, Debug, Decode {
    pub let totalEntries: Int
    pub let totalBytes: Int
}

pub struct ManifestStore<DB: sql.SqlExecutor> {
    let db: DB
}

impl<DB: sql.SqlExecutor> ManifestStore<DB> {
    pub func initSchema() -> Result<Void, sql.SqlError> {
        let ddl = "CREATE TABLE IF NOT EXISTS entries (url TEXT NOT NULL, local_path TEXT NOT NULL, status INTEGER NOT NULL, bytes INTEGER NOT NULL, gzipped INTEGER NOT NULL)"
        let _ = sql.exec(self.db, ddl)?
        return .ok(())
    }

    pub func insertBatch(_ entries: [ArchivedEntry]) -> Result<Int, sql.SqlError> {
        var rows: [[sql.SqlValue]] = []
        for e in entries {
            rows = rows.appending([
                .text(e.url),
                .text(e.localPath),
                .int(e.status),
                .int(e.bytes),
                .int(if e.gzipped { 1 } else { 0 }),
            ])
        }
        return sql.execBatch(
            self.db,
            "INSERT INTO entries (url, local_path, status, bytes, gzipped) VALUES ($1, $2, $3, $4, $5)",
            batch: rows
        )
    }

    pub func allEntries() -> Result<[ArchivedEntry], sql.SqlError> {
        sql.queryAllDecoded(self.db, "SELECT url, local_path, status, bytes, gzipped FROM entries ORDER BY url")
    }

    pub func summary() -> Result<ManifestSummary, sql.SqlError> {
        sql.queryOneDecoded(self.db, "SELECT COUNT(*) AS total_entries, COALESCE(SUM(bytes), 0) AS total_bytes FROM entries")
    }
}

pub func encodeManifest(_ manifest: ArchiveManifest) -> Result<String, JsonError> {
    json.encode(manifest)
}

# func main() {
#     match sqlite.inMemory() {
#         case let .ok(db) => {
#             let store = ManifestStore(db: db)
#             assert(store.initSchema().isOk)
#             let batch = [
#                 ArchivedEntry(url: "https://example.test/", localPath: "index.html", status: 200, bytes: 120, gzipped: true),
#                 ArchivedEntry(url: "https://example.test/a.css", localPath: "a.css", status: 200, bytes: 80, gzipped: false),
#             ]
#             assert(store.insertBatch(batch) == .ok(2))
#             match store.summary() {
#                 case let .ok(s) => assert(s == ManifestSummary(totalEntries: 2, totalBytes: 200))
#                 case .err(_) => assert(false)
#             }
#             match store.allEntries() {
#                 case let .ok(items) => {
#                     assert(items.count == 2)
#                     assert(items[0].gzipped && !items[1].gzipped)
#                     let manifest = ArchiveManifest(seedUrl: "https://example.test/", entries: items)
#                     match encodeManifest(manifest) {
#                         case let .ok(text) => {
#                             let back: Result<ArchiveManifest, JsonError> = json.decode(text)
#                             assert(back == .ok(manifest))
#                         }
#                         case .err(_) => assert(false)
#                     }
#                 }
#                 case .err(_) => assert(false)
#             }
#         }
#         case .err(_) => assert(false)
#     }
# }
```

---

## 8. Streaming binary assets and publishing files

The crawler reserves workers with `tasks.withPool`. Each worker opens
a [streaming HTTP response](../stdlib/tls-and-http.md#reading-a-response-in-chunks).
A non-success status ends the transfer early. For a page, the worker
reads at most 50,000,000 decoded bytes, discovers links and feeds new
jobs back to `streams.worklist`. The next stage rewrites HTML or CSS.
It uses `par let` to hash the final bytes and optionally compress them.
The last stage publishes the prepared page.

For a binary asset the worker only needs one pass. A successful read
produces up to 16 KiB. The pump writes each chunk to the original file,
the digest and the compressor before it asks for more. The digest in the
manifest describes the original bytes. A successful `use` block writes the gzip
trailer and can still fail. For a small test, replace the two files with
in-memory destinations.

```finch
import bytes
import compress
import hash
import http
import io

struct Receipt {
    let size: Int
    let digest: String
}

enum SaveError {
    case status(Int)
    case io(IOError)
}

impl Display for SaveError {
    func description() -> String {
        match self {
            case let .status(code) => f"unexpected status {code}"
            case let .io(error) => f"{error}"
        }
    }
}

func save<R: io.ByteReader, W: io.ByteWriter, G: io.ByteWriter>(
    _ head: http.ResponseHead,
    _ body: R,
    raw: W,
    compressed: G
) -> Result<Receipt, SaveError> {
    guard head.status == 200 else { return .err(.status(head.status)) }
    let input = io.limitReader(body, maxBytes: 50_000_000)
    let digest = hash.Sha256.streaming()
    let size = compress.gzipWriter(compressed).use { gzip in
        let outputs = io.teeWriter(raw, io.teeWriter(digest, gzip))
        return io.pumpBytes(from: input, to: outputs)
    }.mapError { e in SaveError.io(e) }?
    return .ok(Receipt(size: size, digest: digest.finalizeHex()))
}

func main() -> Result<Void, http.BodyError<SaveError>> {
    let client = http.mockClient([("/logo", http.Response.ok("abc"))])
    let request = http.Request.get("https://example.test/logo")
    let raw = bytes.ByteWriter.empty()
    let gz = bytes.ByteWriter.empty()
    let receipt = client.withResponseBody(request) { head, body in
        save(head, body, raw: raw, compressed: gz)
    }?
    precondition(receipt.size == 3)
    precondition(receipt.digest == hash.sha256Hex(raw.toBytes()))
    precondition(compress.gunzip(gz.toBytes()).ok() == .some(raw.toBytes()))
    return .ok(())
}
```

At exactly 50,000,000 bytes the [limited reader](../stdlib/io.md#copying-bytes-with-a-limit)
checks for EOF with one more read of at most one byte. If there is
another byte the transfer fails with `.limitExceeded`. None of the sinks
receives that byte. While one sink can have accepted more than another
at failure, the archiver discards both staged outputs.

### Publishing a page and its sidecar

The example opens an [`fs.Root`](../stdlib/fs-and-process.md) once.
`storage.finch` stages both files with `stageFile`. No final name is
visible until the writes and gzip trailer have succeeded.

1. Save a small publication record with the file identities and
   content digests. Publish the gzip sidecar first and the original
   second. Each rename requires a free destination. If another writer
   wins the second name, roll back the sidecar this worker created.
2. Send the completed entry to the manifest writer. It batches up to
   50 rows or 100 ms of work. After the inserts succeed, remove the
   publication records and write the final JSON summary atomically.
3. On failure, drain the pipeline before reconciling publication
   records with SQLite. Repeat this check on startup. Keep files
   referenced by successful rows. Remove an uncommitted file only
   when both its identity and content still match the record.
   `root.readChunks(_:matching:)` checks the file identity on the open
   handle and recomputes the digest one chunk at a time. A replacement
   at the same name cannot change which file supplies later chunks.

Choose a fresh output directory for each snapshot. Use a directory
under your control and run one archiver per output directory. Each
rename is atomic. The two renames and SQLite insert are separate
operations. A crash can leave a private staging file or publication
record. The next run reconciles recorded publications without
overwriting files that have taken their place.

### Measuring a single binary download

From the repository root, start the local measurement with Python 3.9
or later on macOS or Linux. Use the release runtime for these larger
downloads. If you build Finch from source, select it explicitly.

```sh
cargo build --release -p finch-rt
finchc build --release --runtime-lib target/release/libfinch_rt.a examples/web_archiver -o /tmp/archiver
python3 examples/web_archiver/measure_streaming.py /tmp/archiver
```

The local server sends a chunked gzip response. After the first 64 KiB
it waits for a write to that asset’s staging directory before sending
more. A client that buffers the whole response before writing would time
out here. After the run, the script compares every file with its gzip
copy and checks the digest and byte count in SQLite.

The archiver gives each request ten seconds, including the time spent
reading and saving the body. If the log reports a timeout, try
`--sizes 1` first. A debug build of the runtime can take more than ten
seconds to process a 40 MiB asset, even on a local connection.

Each response can contain up to 50,000,000 decoded bytes. To try a
larger archive, split the work across several assets. This command
requests four distinct 32 MiB files with two workers.

```sh
python3 examples/web_archiver/measure_streaming.py /tmp/archiver --sizes 32 --assets 4 --workers 2
```

| Decoded assets | Worker limit | Peak resident memory on one Apple silicon Mac |
| --- | ---: | ---: |
| 1 × 1 MiB | 1 | 15.25 MiB |
| 1 × 40 MiB | 1 | 15.19 MiB |
| 1 × 47 MiB | 1 | 15.52 MiB |
| 4 × 32 MiB | 1 | 16.27 MiB |
| 4 × 32 MiB | 2 | 16.50 MiB |
| 4 × 32 MiB | 4 | 17.73 MiB |

These sample measurements include runtime startup and exclude the server
process. They vary with the machine, allocator and build. Each concurrent
download needs its own buffers. Text rewrites can retain an entire page.

### Checking failed downloads

Use the same binary to check the error paths against a loopback server.

```sh
python3 examples/web_archiver/check_failures.py /tmp/archiver
```

One run gives the archiver process a 512 KiB file size limit so a real
write fails. The server also tests an early disconnect and a response
one byte over the 50,000,000-byte limit. The script checks the exit status
and diagnostic, then looks in the output directory and SQLite. A failed asset must
leave no original, gzip copy, staging file or successful manifest row.
The file size limit applies only to the child process in that run.

---

## 9. Testing Offline with Mocks & Running Live

### Testing offline with `MockHttpTransport`, `MemFs` & `sqlite.inMemory()`

This small test exercises a retry, a file write and a database insert.
The server first replies with status 503. The retry gets a page that
the test can save and index. All three operations run in memory.

```finch
import fs
import http
import sql
import sqlite
import time

func verifyOfflineStack() -> Result<Int, String> {
    let mock = http.MockHttpTransport.create()
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.text(503, "busy")))
    mock.enqueue(.get, "https://example.test/", outcome: .respond(http.Response.ok("<h1>Finch</h1>")))

    let client = http.clientWithTransport(mock)
        .withUserAgent("finch-web-archiver/0.1")
        .withRetries(maxAttempts: 3, delay: time.Duration.zero)
    let resp = client.get("https://example.test/").mapError { e in f"{e}" }?
    precondition(resp.status == 200 && mock.requestCount() == 2)

    let mem = fs.MemFs.empty()
    mem.createDirAll("/snap").mapError { e in f"{e}" }?
    mem.atomicWriteBytes("/snap/index.html", resp.body).mapError { e in f"{e}" }?

    let db = sqlite.inMemory().mapError { e in f"{e}" }?
    let _ = sql.exec(db, "CREATE TABLE pages (url TEXT NOT NULL, status INTEGER NOT NULL)").mapError { e in f"{e}" }?
    let _ = sql.exec(db, "INSERT INTO pages VALUES ($1, $2)", params: [.text("https://example.test/"), .int(resp.status)]).mapError { e in f"{e}" }?
    return sql.queryOne(db, "SELECT COUNT(*) AS n FROM pages", decodeRow: { r in r.int("n") }).mapError { e in f"{e}" }
}
# func main() {
#     assert(verifyOfflineStack() == .ok(1))
# }
```

### Run the deterministic `@Test` suite

```sh
finch test --manifest-path examples/web_archiver/finch.toml
```

The offline tests exercise the real SQLite schema, mock responses,
and both in-memory and temporary output directories. They cover sink
failure, a competing writer at either rename, failed manifest inserts
and recovery after interruption.

### Archive a live HTTPS site

Set a concurrency limit and use a fresh destination. The HTTP/1.1
client verifies the server name for HTTPS requests.

```sh
finch run --manifest-path examples/web_archiver/finch.toml -- \
  https://www.iana.org/domains/reserved \
  --out /tmp/finch-iana-snap \
  --max-pages 6 \
  --max-depth 1 \
  --concurrency 4 \
  --gzip
```

### Inspecting the generated SQLite manifest and offline links

```sh
sqlite3 /tmp/finch-iana-snap/manifest.sqlite \
  "SELECT local_path, status, http_version, depth, bytes, gzipped FROM archived_entries ORDER BY id;"
```

Open a saved HTML file in a browser. Links to other archived documents
are relative to that file. Compare the `sha256` column against the final
uncompressed bytes on disk.

---

## 10. Companion Script: DNS-over-HTTPS Racer (`par let`)

`examples/doh_dns_racer.finch` sends the same A question to Cloudflare
and Google with [`DnsClient.https`](../stdlib/ip-and-dns.md#dns-over-https).
The two `par let` calls run together. The leaderboard waits for both
latencies and caches the faster successful answer in a `sync.ConcurrentMap`.
The shortest TTL in the chain of aliases and addresses sets the lifetime
of that entry. A TTL of zero skips the cache.

Run the tests with local replies or send public names to both resolvers.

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
