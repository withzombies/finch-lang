# `finch-syntax`

Turn a Finch source file into an abstract syntax tree (AST). This is the
first compiler stage shared by the compiler, language server and tools.

[`parse_with_target`](src/lib.rs) takes a file ID, its text, a target
environment and a diagnostic bag. The [lexer](src/lexer/) produces tokens
with byte spans. [Conditional compilation](src/cond_compile.rs) selects
the active `#if` branches. The [parser](src/parser/) builds [AST nodes](src/ast/)
and can recover enough structure for editor queries after an error.
Inspect the diagnostic bag before using the result as a valid program.

To review a change to labeled calls, compare the [syntax reference](../../guide/src/syntax.md)
with an AST dump. [Semantic analysis](../finch-sema/README.md) resolves
which declaration a parsed call refers to.

```sh
finchc dump-ast examples/travel_quote.finch
cargo test --locked -p finch-syntax
cargo test --locked -p finch-fmt --test fmt_corpus
```

Add a valid example and a malformed one that checks the diagnostic
location. Token changes also affect the [formatter](../finch-fmt/README.md),
which preserves inactive source and verifies the resulting token stream.
