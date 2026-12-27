# `finch-stamp`

`finchc` and `libfinch_rt.a` are separate files, so one can be older than
the other. This library computes a stamp from the runtime's sources. The
build scripts of [`finch-rt`](../finch-rt/build.rs) and [`finchc`](../finchc/build.rs)
both call it. The archive exports the stamp as a symbol name, and the
[runtime locator](../finchc/src/runtime_locator.rs) refuses an archive with
a different one.

The stamp covers `src/`, `Cargo.toml` and `build.rs` of `finch-rt`,
`finch-abi`, `finch-exports` and `finch-text`, and the workspace's
`Cargo.toml` and `Cargo.lock`. It uses relative paths and file contents, so two copies of
the same tree agree. When the runtime starts to depend on another crate of
this workspace, a test here fails until you add it to `CRATES`.

The stamp says nothing about Cargo features, the profile or the Rust
version. It is a check against mistakes and offers no protection against
a file that somebody changed on purpose.

```sh
cargo test --locked -p finch-stamp
finchc --version --verbose
```
