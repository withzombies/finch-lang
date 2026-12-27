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
| Which definitions and signatures are visible? | [Declaration collection](src/collect.rs) |
| Why did a call or pattern acquire this type? | [Expression checking](src/infer.rs) and [types](src/ty.rs) |
| May this reference cross a task boundary? | [Isolation analysis](src/isolation.rs) and [the ownership guide](../../guide/src/isolation-and-sending.md) |
| Can a cleanup action suspend? | [Exit checks](src/exit_check.rs) |

```sh
finchc dump-hir examples/actor_and_locks.finch
cargo test --locked -p finch-sema
```

When changing a rule, include both an accepted program and a rejected
one with a precise span. [Actor and move tests](tests/actors_and_moves.rs)
show the pattern. Rebuild the compiler after changing an embedded
standard library source.
