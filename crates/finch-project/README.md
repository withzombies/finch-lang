# `finch-project`

The project model that [`finchc`](../finchc/README.md), [`finch`](../finch-pkg/README.md),
[`finch-lsp`](../finch-lsp/README.md) and [`finch-bindgen`](../finch-bindgen/README.md)
share. It reads files and decides nothing about a build.

| Module | What it holds |
| --- | --- |
| [`manifest`](src/manifest.rs) | The one schema of `finch.toml`, its rules and the `[rust.*]` sections |
| [`sources`](src/sources.rs) | `[sources]`, `finch.lock`, `finch.local.toml`, the store and vendored copies |
| [`files`](src/files.rs) | The folders of `[files]` that a program carries |
| [`version`](src/version.rs) | Versions of packages and the ranges that a request allows |

A manifest fails with an [`Error`](src/error.rs) that has no text of its own.
`BindgenError` in [`finch-bindgen`](../finch-bindgen/src/error.rs) takes it
with `From` and holds the code and wording of each case, so `finchc`,
`finch` and the editor print one failure in one way.

```sh
cargo test --locked -p finch-project
cargo test --locked -p finch-pkg --test manifest_rules --test sources
```
