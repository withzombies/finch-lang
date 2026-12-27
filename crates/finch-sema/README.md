# `finch-sema`

Resolve names, check types and enforce Finch's ownership rules. Its typed
high-level intermediate representation (HIR) supplies both editor queries
and [MIR lowering](../finch-mir/README.md).

For one in-memory file, start with `check_source`. For a program with
several modules use `check_package` and supply the desired target. See
[the public entry points](src/lib.rs) and [the input model](src/module_loader.rs).
The editor and batch compiler share `analyze_loaded_package`.

| Question | Start here |
| --- | --- |
| How does a standard module become available? | [Embedded source list](src/module_loader/standard_sources.rs), one row for its import name, reserved number and files |
| Which files on disk form a module? | [Directory discovery](src/module_loader/directory.rs) |
| What does a Rust binding or another package tell the checker? | [External summaries](src/module_loader/summary.rs) |
| When may a file use the library's private declarations? | [Toolchain sources](src/module_loader/toolchain.rs) |
| Which definitions and signatures are visible? | [The pass over a package](src/collect/package.rs) and [the tables it fills](src/collect/context.rs) |
| Which names exist before a program declares any? | [The prelude and native library](src/collect/seed.rs) |
| Why did a call or pattern acquire this type? | [Expression checking](src/infer/expr.rs), [calls](src/infer/calls.rs) and [types](src/ty.rs) |
| Which implementation of a trait applies? | [Search](src/traits/search.rs), after [the coherence check](src/traits/coherence.rs) |
| May this reference cross a task boundary? | [Facts about types](src/isolation.rs), [captures](src/closures/captures.rs), [moved values](src/ownership.rs) and [the ownership guide](../../guide/src/isolation-and-sending.md) |
| Can a cleanup action suspend? | [Exit checks](src/exit_check.rs) |
| Does an edit of a body reach other packages? | [Fingerprints](src/meta/fingerprint.rs) |

```sh
finchc dump-hir examples/actor_and_locks.finch
cargo test --locked -p finch-sema
```

When changing a rule, include both an accepted program and a rejected
one with a precise span. [Actor and move tests](tests/actors_and_moves.rs)
show the pattern. Rebuild the compiler after changing an embedded
standard library source.
