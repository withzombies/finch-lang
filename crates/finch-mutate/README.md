# `finch-mutate`

`finch mutate` asks whether the tests of a package would notice a small change
in its code. This crate makes the changes: it knows the kinds, finds their
places and puts all of them into one program. The
[guide](../../guide/src/mutation-tests.md) shows the command,
[`finch-pkg`](../finch-pkg/src/test_runner/mutate.rs) runs it, and
[`finchc`](../finchc/src/testing/changes.rs) runs the tests.

## From the source to the report

1. `finch-sema` infers a body and gives it to the
   [rewriter](src/rewriter.rs), before it checks ownership, tasks and complete
   matches. So a form that breaks one of these rules is an error of the program.
2. The rewriter goes through the syntax and the typed body together. Only an
   expression or statement that a person wrote [has a node](src/written.rs) of the same kind and span in the syntax.
3. Each transform of the [catalog](src/catalog.rs) names the other forms of a
   place, and [`build`](src/build.rs) puts them beside the first form. Each
   has a number.
4. If the program has an error now, [`check`](src/check.rs) finds the form by halves and leaves it
   out with the reason.
5. The runtime reads which number is in use. See
   [`finch-abi`](../finch-abi/src/changes.rs) for the notes that the first run of each test writes.

## Add a kind

Write one `impl Transform` in [`transforms.rs`](src/transforms.rs) and one row
in the catalog. The command, the report, `allow` comments and the help read
that row. Add the same row to the guide and an example to
[`tests/examples.rs`](tests/examples.rs). Both tests fail without them.
Then run it over a few packages with `finch mutate --only <kind> --all` and read
what nobody noticed. A kind of which more than half asks for nothing does not run by default.

```rust,ignore
impl Transform for Equal {
    fn name(&self) -> &'static str {
        "equal"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((Eq, ..)) => make.operator(Ne),
            Some((Ne, ..)) => make.operator(Eq),
            _ => {}
        }
    }
}
```

For a function of the library, add a row to
[`stdlib/mutations.tsv`](../../stdlib/mutations.tsv) instead, with the function or value that
stands there and the question for a test. Add a call of it to
[`tests/neighbors.rs`](tests/neighbors.rs), which fails without one.

[`interface.rs`](src/interface.rs) speaks of Finch alone: no type of the
compiler, and nothing about tests. Keep it so. It can become a module for
Finch programs.

## Test it

```sh
cargo test --locked -p finch-mutate --test kinds --test examples --test neighbors
# Every change of the whole library type checks, and its MIR verifies.
# Without --release it leaves out the optimized MIR.
cargo test --release --locked -p finch-mutate --test library
# A test that is left out for a change would have passed with it.
FINCH_MUTATE_MODULES="uri toml" cargo test --release --locked -p finch-pkg --test mutate_library
```
