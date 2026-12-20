# `finch fmt`

Format Finch source from the [`finch` package tool](../finch-pkg/README.md).
The Cargo crate `finch-fmt` provides the formatter library. The command
writes changes in place by default.

## Review and apply

```sh
finch fmt --check
finch fmt -v
finch fmt --check
```

`--check` prints a unified diff and exits `1` if formatting would change a
file. A clean check exits `0`. `-v` or `--verbose` names the files rewritten
by a normal run. A syntax or I/O error also fails the command. A file that
fails validation stays untouched. Other files may already have been formatted.

Here is the change to a small program.

```diff
-func main(){
-let n=2+3
-print(n)
+func main() {
+    let n = 2 + 3
+    print(n)
 }
```

## Choose files

| Command | Selection |
| --- | --- |
| `finch fmt` | The package selected from the current directory |
| `finch fmt --workspace --check` | All workspace members, with no writes |
| `finch fmt -p pulse_hub --manifest-path examples/workspace_demo/finch.toml` | One member, from the repository root |
| `finch fmt src/main.finch tests/` | The named file and all Finch files under the directory |

Explicit paths take precedence over package discovery. The recursive walk
skips hidden directories and `target/`. It sorts and deduplicates paths.
See [file selection](../finch-pkg/src/fmt_cmd.rs).

## What gets checked

The [scanner](src/scanner.rs) preserves comments and conditional source.
The [layout rules](src/rules.rs) control whitespace and indentation.
The default configuration uses four spaces and a target width of 100 columns.
The formatter parses the active host branch and compares tokens across
branches. It checks that a second formatting pass gives the same text.
It refuses the rewrite if a check fails.

Use [`finch lint`](../finch-lint/README.md) for changes that require type
information. For instance, formatting preserves `var`. The linter can
suggest `let` when the binding never changes.

## Library entry points

[`format_source` and `format_file`](src/lib.rs) take a `FormatConfig`.
A successful `FormatOutcome` contains the formatted text, whether it changed,
and an optional [unified diff](../finch-diagnostics/src/diff.rs). Pass
`check = true` to `format_file` to inspect a result without writing.

```sh
cargo test --locked -p finch-fmt
cargo test --locked -p finch-pkg fmt
```

See also the [formatting chapter](../../guide/src/testing-formatting-and-editors.md).
