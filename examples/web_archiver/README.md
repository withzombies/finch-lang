# Website archiver

Download a site, rewrite links so the pages work offline and record each
request in SQLite and JSON. Add `--gzip` for a compressed copy of each file.

## Start with a tiny site

From this directory, run the crawler against an in-memory HTTP service,
filesystem and SQLite database. You can do this offline.

```sh
finch test testArchiverEndToEndOfflineWithMemFsAndMocks
```

The [home page](src/archiver_test.finch) links to About twice, and About
links home. You should see one passing test. It checks that the crawler
makes just three requests, including the stylesheet, and that both pages
link to the right local file.

## Follow a download

1. [`main.finch`](src/main.finch) chooses the real HTTP client and disk
   storage. The test passes replacements to the same `runArchiver`.
2. [`crawler.finch`](src/crawler.finch) creates a shared `CrawlContext`
   class. Workers can use it to fetch different pages at the same time.
3. [`frontier.finch`](src/frontier.finch) checks a batch of links in one
   actor turn. `Frontier.admit` reserves a name and a page slot together.
   It returns a `Discovery` struct with the jobs to queue and the local
   paths to use in the current page.
4. [`stages.finch`](src/stages.finch) queues new downloads after the turn
   ends. It rewrites text using [URL helpers](src/url_rewrite.finch).
   Binary files stream straight to [storage](src/storage.finch).
5. The loop in `CrawlContext.crawl` pulls batches of results and writes
   [manifest rows](src/manifest.finch) on the calling task.

Try `finch test testTwoPagesCompeteForOneSlot` to see what happens when two
different links compete for the last slot. Either worker can win.

## Run the command

Run all tests and inspect the command-line options from this directory.

```sh
finch test
finch run -- --help
```

To exercise the real HTTP client, disk writes and SQLite without leaving
your machine, run the local fixtures with Python 3.9 or newer. Each starts
a server on `127.0.0.1` and removes its temporary files when done.

```sh
finch build --release
python3 measure_streaming.py target/release/web_archiver --sizes 1
python3 check_failures.py target/release/web_archiver
```

The first fixture checks the saved file, gzip copy and SQLite entry.
The second checks cleanup after a file size limit, a disconnect and an
oversized response. For the [40 MiB measurement](../../guide/src/projects/website-archiver.md#measuring-a-single-binary-download),
link the release Rust runtime. A debug runtime can exceed the ten-second
request deadline even with optimized Finch code.

## Archive a public website

```sh
finch run -- https://www.iana.org/domains/reserved --max-pages 6 --max-depth 1 --concurrency 4 --gzip
```

This command makes live HTTPS requests. By default the CLI prints a
fresh output path in the system temporary directory. Use `--out DIR` to
choose a fresh directory of your own. Open `manifest.json` and follow the
`localPath` of a successful entry to read its saved copy.

The [project walkthrough](../../guide/src/projects/website-archiver.md)
covers tracing, streaming, failure recovery and local measurements.
