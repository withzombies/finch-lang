# `finch lint`

Check Finch code for mistakes, unclear APIs and avoidable work. Both
[`finch`](../finch-pkg/README.md) and [`finchc`](../finchc/README.md) use
the `finch-lint` crate. It reads parsed source and resolved types after
the compiler has checked the program.

## Run the linter

```sh
finch lint --list
finch lint
finch lint --workspace --deny-warnings
finch lint -p pulse_hub --manifest-path examples/workspace_demo/finch.toml
finch lint --extended src/main.finch
finchc lint examples/travel_quote.finch
```

Use a package or a directory to check files that share a module. A standalone
file is checked in isolation. `--target linux-x64`, for example, selects
the Linux x64 branches in conditional source.

| Option | Effect |
| --- | --- |
| `--list` | Show rule codes, groups, names and fix availability. No project required. |
| `--extended` | Add optional design heuristics to the default checks. |
| `--deny-warnings`, `-D warnings` | Exit `1` on any warning. Compile errors always stop the check. |
| `--allow RULE` | Suppress a code or name. Repeat for multiple rules. |
| `--dry-run` | Show the proposed unified diff without modifying files. Also works with `--fix`. |
| `--fix` | Apply checked edits and report remaining warnings. |

## Review a change

For a binding like `let pair = open()?` followed by `let session = pair.0`
and `let hello = pair.1`, `L0016` can combine the three lines into
`let (session, hello) = open()?`. It preserves the one call and the
error propagation. When the code also uses `pair` as a whole, the original
binding has a purpose.

```sh
finch lint --dry-run
finch lint --fix
finch fmt --check
finch test
```

The preview shows the final text even when one change enables another.
`--fix` rechecks the selected targets in memory before writing. It skips
edits that would discard comments and takes special care with conditional
source and sibling imports. It refuses to replace a symlink or a file
that changed since it was read. Review the diff and run your tests.
The exit status under `--deny-warnings` reflects the original warnings
for a preview and the remaining warnings for `--fix`.

[The language server](../finch-lsp/README.md) also offers individual quick
fixes against the editor buffer. API choices such as the following one
always stay with the author.

## When a Boolean means success

Use `finch lint --extended` to enable `L0027` in a project, or
`finch doctest guide/src --extended` to check the book. Add
`--deny-warnings` to either command to fail on warnings.

A lookup returning `(Int, Bool)`
might return `(index, true)` and `(-1, false)`. Each caller has to remember
which index is meaningful. With `(Thing?, Bool)` the caller can also face
`(nil, true)`. A single enum ties the data to the outcome.

* Use `T?` when there is simply no value.
* Use `Result<T, E>` when callers need a reason for failure.
* Give each outcome a name when the caller must take different actions.

Here the caller might reuse an entire row, reuse just a name, or send both
fields. Row zero is valid. Each case carries exactly the information needed.

```finch
enum Lookup {
    case exact(Int)
    case nameOnly(Int)
    case missing
}

func find(_ name: String, _ value: String) -> Lookup {
    if name != ":path" { return .missing }
    if value == "/" { return .exact(0) }
    return .nameOnly(0)
}

func main() {
    let description = match find(":path", "/demo") {
        case let .exact(i) => f"reuse row {i}"
        case let .nameOnly(i) => f"reuse name {i}"
        case .missing => "send both"
    }
    precondition(description == "reuse name 0")
}
```

See the real [HPACK lookup](../../stdlib/http/hpack.finch) and
[QPACK encoder](../../stdlib/http/qpack.finch). The lint checks either
order of a two-element return value. It looks for evidence such as
`ok` or `found`, a presence test on the returned value itself, or
success and failure branches with a placeholder or a lookup-like name.
It follows `let` bindings by identity and skips unrelated tuples, two
Booleans, mutable snapshots and returns inside nested closures.

Intent can remain ambiguous. For example, `(price, fromCache)` carries
two independent facts. An explicit label like `(price: Int, fromCache: Bool)`
keeps that meaning clear even if one branch returns a zero price. The
lint never changes an API.

## All rules

`Yes` in the Fix column means a rule **can** offer a rewrite. The exact
source and its uses determine whether an edit is available.

| Code | Rule | Group | Fix | What to review |
| --- | --- | --- | --- | --- |
| `L0001` | `never-mutated-var` | Default | Yes | Prefer `let` for a local that never changes. |
| `L0002` | `c-style-index-loop` | Default | No | Iterate over elements when the index only selects the next one. |
| `L0003` | `collapsible-match` | Default | No | Use an Optional or Result operation for a simple two-arm match. |
| `L0004` | `anonymous-wide-tuple` | Default | No | Give a return value with three or more fields a named type. |
| `L0005` | `too-many-parameters` | Default | No | Consider grouping more than six parameters. |
| `L0006` | `redundant-bool-expr` | Default | Yes | Simplify literal comparisons, double negation and boolean branches. |
| `L0007` | `repeated-compile-in-loop` | Default | No | Move repeated regex compilation outside a loop. |
| `L0008` | `sequential-work-in-loop` | Default | No | Review serial blocking work inside a loop for possible concurrency. |
| `L0009` | `manual-middleware-stack` | Default | No | Use the HTTP library’s built-in client constructors. |
| `L0010` | `deep-nesting` | Default | No | Flatten control flow nested more than four levels deep. |
| `L0011` | `prefer-guard-early-return` | Default | No | Use a guard to exit a loop iteration or flatten nested conditions. |
| `L0012` | `single-line-if-else-statement` | Default | No | Expand a single-line if/else statement or bind its result. |
| `L0013` | `redundant-test-import` | Default | Yes | Remove `@Test` from an import that is for tests anyway, or that a regular import covers. |
| `L0014` | `file-too-long` | Default | No | Split source files longer than 500 lines. |
| `L0015` | `unused-import` | Default | Yes | Remove unused imports or move them to the file that uses them. |
| `L0016` | `prefer-tuple-destructuring` | Default | Yes | Bind tuple elements by name instead of reading several positions. |
| `L0017` | `prefer-is-empty` | Default | Yes | Use `isEmpty` for a collection or string count compared to zero. |
| `L0018` | `unused-result` | Default | No | Handle a discarded Result or explicitly ignore it with `let _ =`. |
| `L0019` | `manual-swap` | Default | Yes | Swap two locals directly with a tuple assignment. |
| `L0020` | `self-assignment` | Default | No | A local is assigned its own value. |
| `L0021` | `self-comparison` | Default | No | Comparing the same local to itself gives a constant answer. |
| `L0022` | `redundant-bool-operand` | Default | Yes | Remove a redundant operand from short-circuit boolean logic. |
| `L0023` | `unused-copy` | Default | No | A synthesized struct copy is discarded without using the replacement. |
| `L0024` | `manual-coalesce` | Default | Yes | Use `??` when an if-let expression only supplies a fallback. |
| `L0025` | `duplicate-condition` | Default | No | An else-if condition repeats an earlier check of the same value. |
| `L0026` | `empty-loop-range` | Default | No | A literal range gives a for loop no values to visit. |
| `L0027` | `boolean-status-return` | Extended | No | Express a payload and a likely success flag as one enum. |
| `L0028` | `endless-recursion` | Default | No | Every path through a function calls it again, so it cannot return. |
| `L0029` | `collection-copied-in-loop` | Default | No | An update in a loop copies the whole collection on every iteration. |
| `L0030` | `collection-copied-through-variable` | Default | No | A collection is changed in a variable while its old place still holds it. |
| `L0031` | `operator-not-arithmetic` | Default | No | The method behind an arithmetic operator joins its sides, ignores one or always stops. |
| `L0032` | `guard-that-fails-a-test` | Default | Yes | Use `#require` instead of a guard or an arm that only fails the test. |
| `L0033` | `collection-read-after-change` | Default | No | A collection is changed while its old value is needed later, which copies it. |
| `L0034` | `field-copied-by-call` | Default | No | A method copies the collection in a field, because something it runs could look at the field or wait. |

## Suppress a deliberate choice

Use `finch lint --allow L0014` or `finch lint --allow file-too-long`.
For an exception that belongs with the source, place a directive on the
same line or directly above the statement or declaration.

```finch
// These are independent measurements for an external reporting format.
// finch-lint: allow(anonymous-wide-tuple)
func reading() -> (Int, Int, Int) { (10, 20, 30) }

func main() {
    let (low, middle, high) = reading()
    precondition(low < middle && middle < high)
}
```

A header directive separated from the first declaration by a blank line
covers the file. Codes and names can be mixed in a comma-separated list.
Use `all` only when you mean every rule. A suppression never hides a
compiler error. See the [guide](../../guide/src/testing-formatting-and-editors.md#suppressing-lints-inline)
for the exact placement rules.

## Adding a rule

Register it in [the catalog](src/catalog.rs), add a [pass](src/rules/)
and call it from [the shared analysis](src/lib.rs). Use typed information
for rules that depend on identity or effects. Send warnings through
`LintContext` so source filters and suppressions apply to the diagnostic
and its [edit](src/fixes.rs). Include positive examples, near misses,
suppression and a second run after each fix.

Update the table above and the [guide catalog](../../guide/src/testing-formatting-and-editors.md#lint-catalog).
The [catalog tests](tests/expanded.rs) check the entries against the
compiler. Run these from the repository root.

```sh
cargo test --locked -p finch-lint
cargo test --locked -p finch-pkg -p finchc --test lint_fixes
cargo test --locked -p finch-lsp --test project_discovery_matrix lint_actions
```
