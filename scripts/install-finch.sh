#!/bin/sh
# Install one coherent host toolchain. cargo install only copies executables.
set -eu
cd "$(dirname "$0")/.."
prefix=${1:-${CARGO_INSTALL_ROOT:-${CARGO_HOME:-"$HOME/.cargo"}}}
target=${CARGO_TARGET_DIR:-"$PWD/target"}
cargo build --locked --release --target-dir "$target" -p finch-rt
mkdir -p "$prefix/lib"
# Publish a complete library even if an editor is building at the same time.
archive=$(mktemp "$prefix/lib/.libfinch_rt.XXXXXXXX")
trap 'rm -f "$archive"' EXIT
install -m 644 "$target/release/libfinch_rt.a" "$archive"
mv -f "$archive" "$prefix/lib/libfinch_rt.a"

for package in finch-pkg finchc finch-lsp; do
    cargo install --locked --root "$prefix" --target-dir "$target" --path "crates/$package"
done
printf 'Installed Finch in %s/bin and its runtime in %s/lib\n' "$prefix" "$prefix"
