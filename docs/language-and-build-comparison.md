# Finch compared with six other application toolchains

**8.0/10 for the language, 5.6/10 for the build system, 7.0/10 overall.**
I would use Finch for a concurrent command-line program owned by one team.
I would hesitate to distribute a library to ten independently released applications.
The difference is how much control each team has over what it builds next week.

This assessment covers [revision `b52c8e8`](https://github.com/withzombies/finch-lang/commit/b52c8e81c3117ba897788a144223f309f7652032).
The target is a native CLI or network service on Finch’s three supported platforms.
The [web archiver](../examples/web_archiver) and [Finch Agent](../examples/finch_agent)
are the reference applications. An iOS app, numerical notebook or embedded system
would give very different results.

Since that revision, the [release workflow](releasing.md) has added
tested toolchain archives and checksums for all three platforms. The
dependency experiments below concern libraries used by applications.
The scores describe the revision tested.

## Scorecard

| Language and tools | Language | Build and packages | Overall | What matters for a Finch application |
| --- | ---: | ---: | ---: | --- |
| **Finch** | **8.0** | **5.6** | **7.0** | Short concurrent code, checked handoffs and a complete local workflow. Independent releases are hard. |
| Rust and Cargo | 9.0 | 9.4 | 9.2 | Precise ownership and very good release controls. More of the ownership design reaches everyday code. |
| Swift and SwiftPM | 8.8 | 8.2 | 8.6 | The closest language comparison. Suspension is visible and actors can admit another call while suspended. |
| C# and .NET with NuGet | 8.4 | 9.0 | 8.6 | Strong library and deployment tools. Native publishing needs attention to library compatibility. |
| Go and Go modules | 8.0 | 9.2 | 8.5 | The closest operational comparison. Small toolchain surface, good diagnostics for running programs, more manual coordination. |
| Python and uv | 7.6 | 8.0 | 7.8 | Excellent for quick tools and consuming libraries. Less static checking and more to arrange for native delivery. |
| Zig and `zig build` | 7.0 | 7.8 | 7.3 | Excellent control of targets and build steps. Application authors take on allocation and lifetime decisions. |

These are engineering judgments. Read differences below half a point as ties.
The overall score weights language at 60% and build at 40%. Each column averages
five equally weighted ratings below. A 5 means routine work needs manual help,
8 means it works well with identifiable gaps, and 10 sets the standard in this group.
The results measure suitability for the application, independent of community size.
There was no cross-language speed benchmark.

| Language | Everyday code | Types and errors | Concurrency and safety | Library abstractions | Diagnostics and API evolution |
| --- | ---: | ---: | ---: | ---: | ---: |
| Finch | 9 | 9 | 9 | 7 | 6 |
| Rust | 7 | 10 | 9 | 10 | 9 |
| Swift | 9 | 9 | 9 | 9 | 8 |
| C# | 8 | 8 | 8 | 9 | 9 |
| Go | 9 | 7 | 8 | 7 | 9 |
| Python | 10 | 7 | 7 | 8 | 6 |
| Zig | 7 | 8 | 6 | 8 | 6 |

| Toolchain | Edit, test and check | Share libraries | Reproduce a dependency graph | Build at scale | Ship and diagnose |
| --- | ---: | ---: | ---: | ---: | ---: |
| Finch | 9 | 3 | 3 | 6 | 7 |
| Cargo | 9 | 10 | 10 | 9 | 9 |
| SwiftPM | 8 | 9 | 8 | 8 | 8 |
| .NET and NuGet | 9 | 10 | 9 | 8 | 9 |
| Go | 10 | 9 | 9 | 9 | 9 |
| uv | 8 | 10 | 9 | 7 | 6 |
| Zig | 8 | 6 | 7 | 9 | 9 |

The two 3s matter most. If a project keeps every dependency in its own
repository and needs no Rust packages, dropping those two criteria gives Finch
**7.3 for the local build workflow**. That is closer to what a developer sees
while writing the archiver.

## Where the language earns its score

Consider this shorter version of the [travel quote](../examples/travel_quote.finch).
The two functions stand in for network calls. They return `Result<Int, CostError>` and keep their ordinary
function signatures. The caller decides whether the calls overlap.

```finch
struct Trip { let nights: Int }
enum CostError { case noRoom }

func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(300) }

func hotel(_ trip: Trip) -> Result<Int, CostError> {
    guard trip.nights <= 5 else { return .err(.noRoom) }
    return .ok(trip.nights * 100)
}

func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}

func main() {
    guard case let .ok(total) = quote(for: Trip(nights: 2)) else {
        precondition(false)
        return
    }
    precondition(total == 500)
    guard case .err(.noRoom) = quote(for: Trip(nights: 6)) else {
        precondition(false)
        return
    }
}
```

If the hotel fails first, Finch requests cancellation of the flight lookup
even if the parent is waiting for `air`. Children finish cleanup before
the error leaves the scope. Remove both `?` operators and each binding holds
its own result. The caller can then match both results and report both failures. This combination
of [structured concurrency](../guide/src/green-threads.md) and
[typed errors](../guide/src/error-handling.md) is worth preserving.

- **Swift** has [`async let`, task groups and isolation](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Concurrency.md).
  Swift’s [reentrant actors](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0306-actors.md#actor-reentrancy)
  allow other work during suspension. Finch keeps the whole turn. This simplifies
  a seat reservation but can put every caller behind one slow download.
- **Go** has [lightweight goroutines](https://go.dev/doc/effective_go#goroutines).
  [`errgroup.WithContext`](https://pkg.go.dev/golang.org/x/sync/errgroup#WithContext)
  handles the group, first error and cancellation signal. Work needs to honor
  the context. Finch also checks whether the arguments can cross tasks.
  Go’s [race detector](https://go.dev/doc/articles/race_detector) checks executed paths.
- **Rust** distinguishes [moving and sharing across threads](https://doc.rust-lang.org/book/ch16-04-extensible-concurrency-sync-and-send.html).
  Finch’s inferred `Send` and caller-side `move` cover common application cases
  with fewer annotations. The names do different jobs in the two languages.
  Rust’s `Sync` is the closer analogy for sharing a reference.
  [Tokio’s `try_join!`](https://docs.rs/tokio/latest/tokio/macro.try_join.html)
  can combine fallible futures in one task.
- **Python** offers [`asyncio.TaskGroup`](https://docs.python.org/3/library/asyncio-task.html#task-groups)
  for scoped work and exceptions. Its [type hints](https://docs.python.org/3/library/typing.html)
  depend on separate tools for enforcement. Finch checks the shape of a failure
  and the safety of a handoff during compilation.
- **C#** makes [task-based asynchronous operations](https://learn.microsoft.com/en-us/dotnet/csharp/asynchronous-programming/)
  visible to callers. Finch keeps ordinary signatures even when a helper starts
  doing I/O. The cost is that the reader needs another way to find waits.
- **Zig** gives callers [explicit control of allocation](https://ziglang.org/learn/overview/).
  Finch uses ARC and value semantics. That is a useful default in a crawler,
  where most of the code handles strings, responses and collections.

The [archiver’s pipeline](../examples/web_archiver/src/crawler.finch) demonstrates
where this scales beyond two calls. One actor admits new URLs. A bounded pool
runs preparation and writes concurrently. A batch of results goes to the
database. The [type choice](../guide/src/choosing-a-type.md) matters more
than the number of tasks. Keep slow operations on a shareable class and let
an actor own short decisions that must be made together.
## What the build system does today

The [package tool](../crates/finch-pkg/README.md) already supports project creation,
workspaces, multiple executables, test dependencies, dependency trees, JSON
metadata, formatting, linting, tests, executable examples and a language server.
The [toolchain run](https://github.com/withzombies/finch-lang/actions/runs/50639715735)
passed all seven jobs, including native builds and packages for macOS arm64,
Linux arm64 and Linux x64. That validates the toolchains themselves.
A downstream app still has to control its own inputs.

### Can another team stay on yesterday’s library?

I made a library called `meter`. Release 1.0.0 returned `1` and 1.1.0 returned
`2`. The client was unchanged between builds. I exposed the second release,
rebuilt using each tool’s normal way to preserve a selection, then explicitly
upgraded the four clients with versioned sources. The fixtures were local.
I used Cargo 1.95.0, Swift 6.4.2, Go 1.27.3, uv 0.13.4 and Finch 0.1.0.
Each row uses a different source mechanism. I assessed .NET and Zig from their
documentation.

| Client | Dependency source and rebuild | After 1.1 appeared | After explicit update |
| --- | --- | ---: | ---: |
| Rust with Cargo | Local Git, `Cargo.lock` and `cargo build --frozen` | 1 | 2 |
| Swift with SwiftPM | Tagged local Git, `Package.resolved` and `swift build --force-resolved-versions` | 1 | 2 |
| Go | Local module proxy, `go.mod` requirement, vendor and build with the proxy off | 1 | 2 |
| Python with uv | Local wheels and a fresh environment from `uv sync --offline --locked` | 1 | 2 |
| Finch | Local path, `version = "=1.0.0"` and `finch run` after replacing the checkout | **2** | Already changed |

A local checkout normally follows edits. Two separate gaps matter here.

1. **Finch packages have no versioned remote source.** The [supported choices](../guide/src/modules-and-workspaces.md)
   are local paths and workspace inheritance. `meter = "1.0.0"` produces a
   useful diagnostic explaining that limitation. A Git submodule or a vendored
   directory can pin code outside Finch.
2. **The same path can carry a misleading constraint.** In a separate control,
   the local `meter` was version 0.1.0. Each of the following entries was accepted
   on its own, and the app successfully called the library.

```toml
[dependencies]
meter = { path = "../meter", version = "99.0.0" }
# Replacing the previous entry with this one also succeeded.
# meter = { path = "../meter", features = ["does_not_exist"] }
```

The [manifest parser](../crates/finch-pkg/src/manifest.rs) accepted the fields and
the [workspace resolver](../crates/finch-pkg/src/workspace.rs) took the path.
The same problem occurred with an inherited workspace entry. **Repaired on 24 December 2026:**
Finch now refuses both keys in a dependency on a Finch package.
Cargo rejected a mismatched local version in the control, as its
[path dependency rules](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#multiple-locations)
require.

### What a clean Finch Agent build actually selected

The [console package](../examples/finch_agent/console/finch.toml) imports
Crossterm directly and also wraps a Rust terminal adapter. I built a fresh copy
with a populated Cargo cache and `CARGO_NET_OFFLINE=true`. I ran
`cargo tree --locked --offline -i smallvec` in all three Cargo roots.

| Cargo root | Selected `smallvec` |
| --- | ---: |
| [Terminal adapter at the reviewed revision](https://github.com/withzombies/finch-lang/blob/b52c8e81c3117ba897788a144223f309f7652032/examples/finch_agent/terminal/Cargo.lock#L663) | 1.16.6 |
| Generated `finch_shim_native` | 1.16.7 |
| Generated `finch_shim_crossterm` | 1.16.7 |

In all three, Crossterm reached `smallvec` through `parking_lot` and
`parking_lot_core`. Both generated wrappers agreed with each other.
The difference was between the standalone adapter and the app build.
The [wrapper builder](../crates/finch-bindgen/src/sema_bridge.rs) invokes Cargo
in separate roots under `.finch-cache`. Each gets its own dependency resolution.
Pinning the direct Rust crate leaves transitive versions open in a fresh wrapper.
A durable application lock needs to describe the graphs the app actually links.

The [subsequent dependency refresh](https://github.com/withzombies/finch-lang/commit/e0177d3a669d56b1c3119f7c55c879e3cf5a0f0b)
brought the adapter to 1.16.7. The snapshot above explains why a new copy of
an unchanged app can still select a different patch version later.

### Is the cache helping after an edit?

| Change | [Workspace demo](../examples/workspace_demo) | Targets compiled out of 5 | [Web archiver](../examples/web_archiver) |
| --- | ---: | ---: | ---: |
| Empty project target directory | 193 ms | 5 | 727 ms |
| Unchanged build | 5 ms | 0 | 5 ms |
| Touch a source file without changing bytes | 4 ms | 0 | 4 ms |
| Append one source comment | 184 ms | 5 | 728 ms |
| Change a private return from `raw` to `raw + 0` | 185 ms | 5 | — |
| Append a comment in a separate integration test | 5 ms | 0 | — |

These are medians of seven measured cycles after one warm-up on an Apple M5 Max.
I timed `finch build --workspace --bins -v` with the packaged macOS arm64 toolchain
in debug mode, including process startup and linking. I cleared only the project
target directory for the clean case. The source edits were in `finch_metrics/src/lib.finch`
and the archiver’s `src/main.finch`. The dash means untested. All eight workspace
tests passed and the release binary ran. Target checks passed for all three platforms.

The [fingerprint](../crates/finch-pkg/src/linker/fingerprint.rs) includes source
contents and upstream fingerprints. Dependencies are still lowered into consumers.
Using only the visible declarations as a cache key could leave old code in a
binary. Start by measuring why each target ran. Then separate checking, code
generation and linking so that reusing a checked client still links the new code.
## What I would change first

### 1. Make the manifest mean what it says

Reject ignored `version` and `features` keys on local and inherited Finch
dependencies until their semantics are implemented. Point at the offending key
and show the version found. Cover test dependencies with the same checks.

Then let two repositories exchange one library. Start with an immutable Git
revision or checksummed source archive, record it in `finch.lock`, and let a
developer update just that library. Give each generated Rust wrapper a stable
lock that lives with the project. Cargo can continue to resolve Rust crates.
A public registry can follow once this works for two private repositories.

Borrow the separation between [Cargo’s locked and offline modes](https://doc.rust-lang.org/cargo/commands/cargo-build.html#manifest-options)
and the explicit upgrade step in [uv](https://docs.astral.sh/uv/concepts/projects/sync/).
[SwiftPM](https://docs.swift.org/package-manager/PackageDescription/PackageDescription.html)
demonstrates how a Git URL plus a resolved revision can work before hosting
a registry. [Go](https://go.dev/ref/mod) uses minimal version selection, with `go.sum` recording content hashes. [NuGet](https://learn.microsoft.com/en-us/nuget/consume-packages/package-references-in-project-files#locking-dependencies)
makes locked restore an explicit CI choice.

**Acceptance test.** A second machine with a populated dependency cache can
build the agent offline, using the same dependency graph. Changing any constraint
that invalidates the lock fails a locked build. An update produces a readable diff.

### 2. Explain what a public function requires

I moved work into a child inside a library without changing the declaration
`pub func inspect(_ flight: Flight) -> Int`. The old implementation returned
`count(flight)`. The new one used `par let result = count(move flight)`
and returned `result`. The client’s old call, `fleet.inspect(plane)`, failed
with `E0421`. Finch pointed to the inner transfer. Passing `move plane`
worked. The exported [module metadata](../crates/finch-sema/src/meta.rs)
changed its ownership and child-task information, and the [language server](../crates/finch-lsp/src/analysis/mod.rs)
already has a helper for showing inferred ownership.

Use the same facts in generated package documentation and an API comparison
command. Flag newly required moves, tighter bounds, removed labels and enum
cases added to previously exhaustive matches. Support deprecation notices with
a replacement. The compiler currently rejects `@deprecated` with `E0122`.
This lets Finch change quickly while showing clients exactly what they must edit.
[Cargo’s documentation workflow](https://doc.rust-lang.org/cargo/commands/cargo-doc.html)
and [compatibility examples](https://doc.rust-lang.org/cargo/reference/semver.html)
are useful starting points. Finch already [generates its own standard library reference](../crates/finchc/src/stdlib_docs/mod.rs).

Two smaller language gaps showed up in programs I checked. A generic identity
function rejected `Mutex<Int>` with `E0441`. Passing a class that owns the lock
worked. Preserve the no-copy rule and explore borrowing a resource generically
if real APIs need it. A user-defined `Table` can offer `table.at(1)` but
`table[1]` failed with `E0342`. A conventional read-only indexing trait could
make custom collections feel native. Both can wait behind the release work.

### 3. Show what a task is waiting for

The [one-seat actor](../guide/src/choosing-a-type.md) ran successfully.
The [mutable class version](../guide/src/isolation-and-sending.md) correctly
failed to compile, but the diagnostic blamed an unknown closure environment.
A better explanation would name `Flight.remaining` and show how each child
reaches it. Reading an old alias after `move` already produces a clear `E0410`.

For slow programs, add a task view with the parent, source location, wait
reason, current actor turn, queue length and cancellation state. Start with
a snapshot and use [Go’s execution trace](https://pkg.go.dev/runtime/trace)
as a model for a timeline. Finch already has [application spans](../guide/src/stdlib/observability.md)
and [native debugging](../guide/src/testing-formatting-and-editors.md#step-through-a-native-executable).
The missing connection is from a parked task back to the call that can wake it.
An editor hint for a possible wait inside an actor would help without requiring
`async` on every helper.

### 4. Scale builds and make releases inspectable

Expose per-target timings, reasons for rebuilding and parallel scheduling of
independent targets. [Zig’s build graph](https://ziglang.org/learn/build-system/)
is a useful example. Test that a private change reaches the final executable
without rechecking every client. Also test the converse with the ownership
change above. A cache hit that hides a newly required `move` is wrong.

Give application authors a release command that identifies the compiler,
runtime, target, link driver and native dependencies. Add a preflight check
for a mismatched installation. The [current cross-build process](../guide/src/getting-started.md)
requires matching host tools and target runtime libraries. [`dotnet publish`](https://learn.microsoft.com/en-us/dotnet/core/tools/dotnet)
and the [Native AOT compatibility guidance](https://learn.microsoft.com/en-us/dotnet/core/deploying/native-aot/)
show how to separate compiling from preparing a deployable artifact.

**My next milestone would be to ship a small Finch library to the archiver and
the agent from a separate repository.** Release a second version that changes
an inferred ownership requirement. Upgrade just one application, inspect the
change and rebuild both offline on all three targets. That one exercise would
test the most important gaps in the scorecard.
