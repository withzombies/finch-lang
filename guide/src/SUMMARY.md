# Summary

# Part I: Getting Started

- [Welcome to Finch](intro.md)
- [Installing & Your First Finch Project](getting-started.md)
- [Coming from Swift, Go, Ruby, or Python](coming-from.md)

# Part II: Language Fundamentals

- [Variables, Types, and Control Flow](basics.md)
- [Finch keywords](keywords.md)
- [Finch syntax at a glance](syntax.md)
- [Functions, Argument Labels, and Closures](functions-and-closures.md)
- [Structs, Classes and Actors](structs-and-classes.md)
- [Choosing a struct, class or actor](choosing-a-type.md)
- [Enums, Optionals, and Pattern Matching](enums-and-matching.md)
- [Typed Errors with `Result` and `?`](error-handling.md)

# Part III: Structuring Programs

- [UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md)
- [Traits, Generics, and Existentials](traits-and-generics.md)
- [Modules, Packages, and Workspaces](modules-and-workspaces.md)

# Part IV: Concurrency, State & Cleanup

- [Green Threads, `par let`, and Scoped Tasks](green-threads.md)
- [Task isolation and `move`](isolation-and-sending.md)
- [Scoped cleanup, actors, mutexes, and streams](actors-locks-and-cleanup.md)

# Part V: I/O, Serialization & Tooling

- [Files and Non-Blocking TCP Networking](files-and-networking.md)
- [JSON Codecs and Importing Rust Crates](json-and-rust-interop.md)
- [Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)

# Part VI: Standard Library Reference

- [Standard Library Overview](stdlib/intro.md)
- [Prelude & Core Traits](stdlib/prelude.md)
- [Primitives & Math](stdlib/primitives-and-math.md)
- [Optional, Result & Algebraic Helpers](stdlib/option-and-result.md)
- [UTF-8 Strings & Text](stdlib/strings.md)
- [Collections & Containers](stdlib/collections.md)
- [Time, Duration & Calendar (`time` & `datetime`)](stdlib/time.md)
- [Structured Concurrency (`tasks`)](stdlib/tasks.md)
- [Synchronization & Services (`sync`)](stdlib/sync.md)
- [Ranges and lazy views (`ranges`)](stdlib/ranges.md)
- [Streams & Pull Iteration (`streams`)](stdlib/streams.md)
- [Working with Paths (`path`)](stdlib/path.md)
- [Non-Blocking I/O & Paths (`io`)](stdlib/io.md)
- [IP addresses and DNS (`ip`, `dns`)](stdlib/ip-and-dns.md)
- [Codecs & Data Formats (`json`, `toml`, `asn1`, `encoding` & `codec`)](stdlib/codecs.md)
- [Binary Data, Memory, Iterators & Big Numbers (`bytes`, `endian`, `mem`, `bits`, `bignum`, `iter`)](stdlib/binary-and-bignum.md)
- [Filesystem, Tempfiles, Watching & Processes (`fs`, `tempfile`, `watch`, `process`)](stdlib/fs-and-process.md)
- [Programs, pipes and command text (`process`, `shlex`)](stdlib/process.md)
- [Sampling and identifiers (`random`, `uuid`)](stdlib/random-and-identifiers.md)
- [Tar and ZIP Archives (`archive`, `tar`, `zip`)](stdlib/archives.md)
- [Hashing, Cryptography, Compression & Regex (`hash`, `crypto`, `compress`, `regex`)](stdlib/security-and-text.md)
- [Pluggable Transports, TLS & HTTP (`io`, `tls`, `http`)](stdlib/tls-and-http.md)
- [Composable SQL & Redis (`sql`, `sqlite`, `postgres`, `mysql`, `redis`)](stdlib/sql-and-redis.md)
- [Structured Logging & Distributed Tracing (`log`, `trace`)](stdlib/observability.md)
- [URIs, Resolution & Paths (`uri`)](stdlib/uri.md)
- [Command-Line Parsing (`cli`)](stdlib/cli.md)
- [Text Formatting & Tables (`fmt`)](stdlib/fmt.md)
- [Terminal Styling & TUI Primitives (`term`)](stdlib/term.md)

# Part VII: Project Walkthroughs

- [Building a Concurrent Website Archiver](projects/website-archiver.md)
