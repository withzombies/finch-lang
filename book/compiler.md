# The first native executable

Start with a program small enough to trace from source to the host linker.

```finch
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, 23)
    print(answer)
}
```

The implemented macOS arm64 driver supports both `swiftc`-style
single-file commands (`finchc build answer.finch -o answer` or
`finchc run answer.finch`) and `cargo`-style `finch.toml` package
directories (`finchc build`, `finchc run`, `finchc check`, `finchc test`,
`finchc new <dir>`, `finchc init [<dir>]`), plus IR inspection
subcommands (`dump-ast`, `dump-hir`, `dump-mir`, `dump-clif`). Running
`./answer` prints `42` followed by a newline and exits with status `0`.
The executable runs without Cargo or the compiler. The first implemented
and tested target is macOS arm64 (`aarch64-apple-darwin`). Bringing up
Linux arm64 second, then Linux x86-64, remains open. These are the only
[supported targets](plan.md).

**Reject** `finchc build answer.finch --target x86_64-pc-windows-msvc` or
`finchc build answer.finch --target x86_64-apple-darwin`: the driver
validates the target triple before selecting an ISA or loading wrappers
and fails with an unsupported-target diagnostic.

## Define the small language first

Accept one source file with named functions, typed parameters and
[caller labels](calls.md), immutable locals, decimal integers, names,
parentheses, addition,
direct calls, and returns. Include `Int` and `Void`. Provide
`func print(_ value: Int)` as the first [prelude](prelude.md) entry.
Seed the resolver with this signature and a known declaration ID.
Lower calls to that ID to the Rust helper. Replace the integer fixture
with the generic declaration when traits arrive. Keep one `print(_:)`
signature in each stage. Require a unique parameterless `main` returning
`Void`. Initially accept straight-line, nonrecursive calls.
Reject syntax outside the subset with a located diagnostic.

**Reject** `let answer = add(19, print(23))`. Highlight the inner call.
Explain that argument two needs an `Int` and `print` produces `Void`.
No object should be linked after an error.

## Walk one call through the compiler

1. Tokenize UTF-8 source with byte spans. Parse with recursive descent.
   Keep the syntax tree independent of Cranelift.
2. Collect function signatures, resolve identifiers to stable local IDs,
   then check bodies. Check arity, types, duplicate declarations, and
   missing returns. Preserve the source span of each operation.
3. Lower to typed local slots and basic blocks. Separate computation from
   control flow. Verify operand types, initialization, and terminators
   before lowering to the backend.
4. Declare all functions before defining any. Use Cranelift's
   [FunctionBuilder](https://docs.rs/cranelift-frontend/latest/cranelift_frontend/struct.FunctionBuilder.html)
   to construct SSA. Lower `Int` as `i64`. Branch to a trap on signed
   addition overflow. Verify generated functions.
5. Use an [ObjectModule](https://docs.rs/cranelift-object/latest/cranelift_object/struct.ObjectModule.html)
   to emit the host object. Invoke the host compiler driver as linker,
   passing the object, runtime archive, and required platform libraries.
   Surface linker failures and keep an optional object for inspection.

Here is the proposed MIR for the entry body, before ARC or cancellation.

```text
bb0: answer = call add(19, 23) -> bb1
bb1: call rt_print_i64(answer) -> bb2
bb2: return
```

Use a generated C entry point returning a process status. It calls the
internal Finch `main` and returns zero on success. The first runtime export
is `extern "C" fn rt_print_i64(value: i64)`. Keep the target ABI explicit
on imported and exported symbols. The helper uses the initial OS thread.
When tasks arrive, the entry point will initialize the runtime and schedule
the root task.

The [MIR design](mir.md) expands the slot and cleanup rules. The
[Cranelift chapter](cranelift.md) follows those blocks into SSA and
through native calls.

## Where later checks belong

Once closure calls enter the subset, attach [trailing blocks](calls.md#matching-the-blocks)
to a single call before parsing a postfix `?`. Keep the labels through
resolution. Type-check each block against its parameter. Recognize
`scoped` by its resolved standard library identity and lower it to
[MIR cleanup](mir.md#scoped-operations). Ordinary calls with an
`onExit:` label use the usual call path.

Pattern coverage runs on typed patterns before lowering to switches.
Region analysis runs over control flow with explicit captures and cleanup
uses. Lower transfers, retain/release, and destruction after those checks.
An eventual call may have normal, error, and cancellation successors,
including cancellation of functions that cannot return errors. The
implemented macOS arm64 backend uses a **two-tier calling convention**:
infallible, non-cancellable leaf functions use direct register or `sret`
returns (`Direct`), while fallible or cancellable Finch functions and all
closures use a uniform 3-exit `(outcome_ptr, ...args) -> u8` convention
(`ThreeExit`) returning `CallStatus` (`0 = Ok`, `1 = Err`, `2 = Cancel`)
with a 16-byte `OutcomeHeader` that carries targeted scope-interruption
`scope_id` flags. Rust panic unwinding stays out of this calling
convention. See [Lowering MIR to Cranelift](cranelift.md#two-tier-calling-convention-and-three-exit-calls)
for the exact layout and lowering.

Keep AST (`finch-syntax`), typed representation (`finch-sema`), MIR
(`finch-mir`), code generation (`finch-codegen`), Rust interop
(`finch-bindgen`), and the CLI driver (`finchc`) as workspace crates,
with `finch-rt` for runtime code and `finch-abi` for shared layout and
symbol definitions. Use `finchc dump-ast`, `dump-hir`, `dump-mir`, and
`dump-clif` so tests can inspect decisions such as the release on a
failed call or the witness thunk generated for an erased trait receiver.

## Keeping associated type inference local

The unit of [inference](traits.md#infer-the-binding-once) is one
conformance. A thousand calls to `next()` should reuse the same answer.
The checker can separate binding from validation. After resolving
the trait and receiver, check any declaration-specific restrictions
before inferring associated types. For the standard [`Cursor`](iteration.md#which-types-can-implement-cursor),
diagnose a non-class receiver at its `impl` even if no loop uses it.
Use the same declaration identity across module boundaries.

1. Collect signatures. Resolve the trait and receiver, then pair methods
   by name and ordered labels. Bind `Self` and align the methods' type
   parameters by position. A method's own type parameter cannot escape
   into a binding shared by every call.
2. Walk paired parameter and result types together. Match fixed outer
   types such as optional, tuple and `Result` structurally. At a direct
   occurrence of `Item`, record the corresponding type and source
   location. Require all candidates to agree after normalization.
   Defer checks that need another binding.
3. Require a binding for each associated type. Check bounds and the
   remaining signatures by substitution. For a [theme](patterns-creation.md#abstract-factory),
   infer `Title` from `title()`, check `Title: Renderer`, then compare
   `font()` with `Title.Font`. Never search for renderers with a given
   font to recover a missing `Title`. An omitted default contributes
   no candidates. Check its body once against the trait contract.
4. Record the checked bindings. Verify a generic body using only its
   declared constraints. At a call, substitute the argument types and
   check those constraints against the stored conformances.

Within one generic signature, group equal types and attach bounds to
the group. In [merge](merge.md#start-with-two-inputs), this makes
`A.Iter.Item: Send` available for `B.Iter.Item` when the items are
equal. Intern type identities and reuse common paths. When
resolving a path like `T.Title.Font`, cache each step by trait member,
receiver and substitutions within the current constraint environment.
Keep facts from one function's `where` clause local to that function.

Track resolutions in progress. Report a cycle if the same unresolved
request needs itself. A finite path through a type whose item is itself
is valid once that binding is known. Bound the work of expanding new
requests too, since growing type arguments can evade a repeated-key
check. Report the path and the exhausted limit separately from a type
mismatch. Use the [scaling tests](plan.md#associated-type-checking-cost)
to choose the limit. This pass never searches method bodies, callers
or alternative implementations.

## Separate compilation and incremental builds

Exchanges 40–43 proposed compact `.meta` files. A package can collect
declarations before body checking, then check independent functions in
parallel. Keep inference local so editing a body rarely changes a public
type. On **macOS arm64**, `finchc` and `finch-sema` implement a
deterministic 4-section JSON `.meta` summary format cached under
`.finch-cache/` (bypassable with `--no-cache`) and fingerprinted with a
64-bit FNV-1a hash over all exported interface facts.

| Section | Implemented JSON `.meta` contents (`finch-sema::meta::ModuleSummary`) |
| --- | --- |
| Identity | `format_version`, `compiler_version`, `abi_version`, package and module names, canonical target triple, 64-bit FNV-1a interface `fingerprint`, `dependency_fingerprints`, and `consulted_prelude_names` |
| Types | Public structs, classes, enums, and type aliases; stored fields, defaults, enum cases, synthesized public `init`/`copy` flags, and inferred `Send` / cycle reachability `TypeFacts` |
| Functions, traits, and conformances | Ordered-label signatures, inferred `callback_summaries`, transitive `exit_summary` effects, exported traits and supertraits, associated-type bindings, witness method slots, and mangled symbols |
| Generic and default templates | Generic function/method and trait-default body `body_fingerprint` entries needed for downstream specialization invalidation |

When rebuilding a package on macOS arm64, `finchc` validates `format_version`,
`abi_version`, canonical target triple, and the recomputed FNV-1a fingerprint
before reusing a cached `.meta` summary. Editing a private function body
without changing exported types, signatures, `Send`/cycle facts, callback
summaries, exit summaries, or generic/default templates yields an identical
interface fingerprint (`InvalidationStatus::Unchanged`) and avoids
re-checking downstream modules. Changing any exported field, enum case,
callback behavior, exit effect, or trait default alters the fingerprint
and invalidates dependents automatically. **Reject** loading a stale or
tampered `.meta` file whose `abi_version`, target triple, or FNV-1a
fingerprint fails verification; `finchc` treats it as incompatible and
rebuilds cleanly from source.

Load the prelude through the same declaration summaries once available.
Track the prelude version and the names consulted during lookup so
a newly introduced ambiguity invalidates the affected calls.

[Callback summaries](closures.md#compiler-checks) are part of the
checked interface. Changing a private helper to retain a callback,
invoke it twice or run it in a worker can change the obligations of
callers several modules away. Propagate changes through forwarding functions before
reusing compiled calls. The source signature alone cannot certify
compatibility.

For [stored closures](closures.md#sharing-a-stored-closure), export
which incoming values must be safe to share and which results retain
their environments. Propagate these requirements through forwarding
calls. Reject a crossing if any possible target lacks the required
proof. Keep these facts separate from type conformance. Inlining or
specialization must never turn one safe argument into a `T: Send` proof.

For [exit actions](scoped.md#checking-exit-actions), infer and export
whether a function may park, block a worker, spawn a child, propagate
failure or run without a proven bound. Track implicit final releases
and keep a source location for each reason. A helper returning `Void`
can still wait. Invalidate callers that relied on a lost guarantee,
including through re-exports. Missing information cannot certify an
exit action. Apply the same checks before and after separate compilation.

Track each [selected trait method](conformance.md#resolve-an-implementation-once)
and the body used to generate its code. Changing a default invalidates
specializations and thunks that used it. An independent replacement
does not depend on that body. Adding or removing a replacement changes
the selected target even when the signature stays identical. Recheck
the conformance and update dependent calls and witness tables.

Export canonical bindings in `.meta`. Track which signatures, bounds
and projected types each check reads. Reuse bindings across private
body edits with unchanged interfaces. If `ScoreCursor.Item` changes,
recheck users of `Scores.Iter.Item` even when `Scores.Iter` is unchanged.
Keep this work separate from regenerating specialized code.

Resolve an imported signature from its summary. Load a generic body only
when instantiating it. If an upstream private body changes without changing
the facts used downstream, rebuild its object and relink. If an exported
enum gains a case, recheck matches. If an exported type gains a possible
back edge, invalidate dependent release paths and pre-send drain decisions
even when its physical size stays fixed. If a wrapper changes blocking
or ownership behavior, regenerate the call path.

Measure parsing, checking, specialization, object emission, and linking
separately. Compare clean builds, an edit to one private function, and
an edit to a common public type. Profile the platform linker before
trying lld or mold on supported hosts. Keep the generic representation
independent of Cranelift so a later release backend can reuse the same
[verified MIR](mir.md).
