# Using a Rust crate directly

How many colors can this terminal display? Crossterm already knows how
to ask. Finch Agent uses that answer to choose a palette. You can call
the same Rust function from Finch without writing any Rust.

Start with the smallest boundary that works.

| What you have | What to write |
| --- | --- |
| A Rust function with the right arguments and result | Select it in `finch.toml` and call it directly. |
| A good operation with an awkward name or hard-to-read arguments | Give it a Finch name and caller labels in the [binding configuration](rust-libraries.md#change-a-name-or-a-label). Labels keep the original order. |
| A Rust library with more detail than the application needs | Put a [public Finch API](rust-libraries.md) over a few selected operations. |
| A borrowed value or a stateful object | Decide [who owns each value](rust-values.md) and how long it lives. |
| A Rust library that takes a closure | [Keep the callback in Rust](rust-closures.md) and give Finch values, a request to answer or a stream of events. |
| A safe Rust `async fn` | [Let Finch poll its future](rust-futures.md). The Finch call returns the final value. |
| A Rust adapter that needs timers, a group of futures or a blocking pool | Add the [`finch-runtime` crate](rust-runtime.md) to the Rust adapter. |
| A C library or raw pointer API | [Write a small Rust adapter](rust-ffi.md). Finch has no direct foreign-function declarations. |

## Importing a public Cargo crate

Install Rust and Cargo on the machine that builds the application.
Start in an empty parent directory and create a package.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new palette
cd palette
```

Append this section to `finch.toml`. The key after `rust.` is the module
you will import. The `crate` field is the Cargo package name. They can
differ.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.crossterm]
crate = "crossterm"
version = "=0.29.0"
exports = ["style::available_color_count"]
```

Replace `src/main.finch` with this program.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import crossterm

func main() {
    let colors: UInt16 = crossterm.availableColorCount()
    print(colors)
}
```

Run `finch check`, `finch tree` and `finch run`. The tree shows a Rust
dependency on Crossterm. The program prints a number that depends on the
terminal environment. In this call, `style::available_color_count` becomes
`availableColorCount` and the Rust `u16` becomes `UInt16`.

Finch generates the binding from the selected public Rust declaration.
It creates a Rust wrapper, asks Cargo to build it as a static library and
links that library into your executable. You can distribute this example
without installing Cargo on the destination machine. A crate that links
other native libraries may still require them on the destination.

### What gets resolved?

The first check may download crates. Cargo resolves the package and
features for the target, and the wrapper uses the exact crate version
Finch inspected. Here `=0.29.0` pins Crossterm itself. A fresh wrapper
can still select newer compatible versions of its dependencies, unless [`finch fetch`](modules-and-workspaces.md#rust-code-in-a-package) wrote a `finch-rust.lock`. A local
Rust crate’s own `Cargo.lock` describes its standalone build. The
generated wrapper is a separate Cargo project.

Once the needed dependencies are cached, try
`CARGO_NET_OFFLINE=true finch build`. An empty cache can make this fail.
The `version` setting here belongs to `[rust.crossterm]`. For a dependency
written in Finch, use a [path or workspace entry](modules-and-workspaces.md#local-dependencies-and-dev-dependencies).

Keep the `palette` package for [the next chapter](rust-libraries.md).
The guide’s [project tests](testing-formatting-and-editors.md#verifying-markdown-examples-with-finch-doctest)
combine these listings with their manifests and run them on every supported platform.

## Selected exports (`exports = [...]`)

A local crate works the same way. From the root of the Finch repository,
try the statistics example. It has no third-party dependencies.

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

```sh
finch run --manifest-path examples/rust_interop_demo/finch.toml
finch test --manifest-path examples/rust_interop_demo/finch.toml
```

The example's `finch.toml` sits next to `src/` and `rust_stats/`.
The path is relative to that manifest. The Rust package has its own
`rust_stats/Cargo.toml` and `rust_stats/src/lib.rs`.

<div class="listing-label"><strong>TOML</strong> <code>rust_interop_demo/finch.toml</code></div>

```toml
[package]
name = "rust_interop_demo"
version = "0.1.0"

[rust.stats]
crate = "rust_stats"
path = "rust_stats"
exports = [
    "weighted_sum",
    "Accumulator::new",
    "Accumulator::push",
    "Accumulator::total",
]
```

The first export takes three integers. The other three operate on a
Rust object. Here are the relevant declarations with the private
bookkeeping omitted.

<div class="listing-label"><strong>Rust</strong> <code>rust_stats/src/lib.rs</code> <span>Simplified</span></div>

```rust
pub fn weighted_sum(base: i64, a: i64, b: i64) -> i64 {
    base + a * 2 + b * 3
}

pub struct Accumulator {
    total: i64,
}

impl Accumulator {
    pub fn new(initial: i64) -> Self {
        Self { total: initial }
    }

    pub fn push(&mut self, value: i64) -> i64 {
        self.total += value;
        self.total
    }

    pub fn total(&self) -> i64 {
        self.total
    }
}
```

Here is a shorter caller you can run in that package.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import stats

func main() {
    let weighted = stats.weightedSum(10, 4, 8)
    let acc = stats.Accumulator.new(10)
    precondition(acc.push(12) == 22)
    precondition(acc.push(20) == 42)
    precondition(acc.total() == weighted)
    print(weighted)
}
```

Both calculations give `42`. The binding `acc` stays fixed. Its handle
refers to one Rust object whose `push` method changes the running total.
The example's two tests check argument order and independence of separate
accumulators.

**Reject** `stats.internalDebugMagic()`. The Rust function is public in
the example crate but absent from the Finch export list. Add an export
only if the Finch package needs it.

## Whole-crate exports (`exports = "*"`)

Set `exports = "*"` in place of the list when every public declaration
in the crate can cross the bridge. A new public Rust function then
becomes part of the binding automatically.

Try that change in a copy of the statistics example. **Reject** the
whole-crate import because the example also declares
`pub fn generic_helper<T>(x: T) -> T`. The wrapper needs a concrete
signature for every exported operation. Restore the list, or expose
a small Rust function that fixes `T` to a supported type.

The [next chapter](rust-libraries.md) follows the color query into Finch
Agent and shows which parts of the terminal API belong in Finch.
