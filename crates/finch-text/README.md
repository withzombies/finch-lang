# `finch-text`

Finch renders each [f-string field](../../guide/src/printing-and-formatting.md)
with the same code in a native executable and in the MIR interpreter.
This library takes Rust values and borrowed UTF-8 and produces a Rust
`String`. It has no access to either Finch heap.

1. The [type checker](../finch-sema/src/formatting.rs) validates each
   presentation code against its value.
2. [MIR lowering](../finch-mir/src/lower_hir/formatting.rs) evaluates the
   value, width and precision once in that order. It passes a
   [flag word](../finch-abi/src/formatting.rs) with the formatting options.
3. [`Field`](src/lib.rs) interprets integer signedness, rounds floats and
   counts grapheme clusters for text. It checks the byte count separately
   before padding. A field can therefore use more bytes than its width.
4. The [native adapter](../finch-rt/src/batteries/format_rt.rs) returns
   an owned Finch string. The [interpreter](../finch-interp/src/runtime.rs)
   enforces its byte budget and stores the result in its simulated heap.

Use independent expected strings when changing a formatting rule. Both
backends share the renderer, so their agreement alone cannot detect a
mistake in the renderer.

```sh
cargo test --locked -p finch-text
cargo test --locked -p finchc --test mir_interpreter -- formatted_fields interpreted_dimensions
cargo test --locked -p finchc --test ergo_compiler_e2e -- f_strings_
```
