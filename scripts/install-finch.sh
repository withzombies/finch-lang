#!/bin/sh
# Install one coherent host toolchain. cargo install copies executables only and
# leaves them to build the runtime from this checkout on first use.
set -eu
cd "$(dirname "$0")/.."
prefix=${1:-${CARGO_INSTALL_ROOT:-${CARGO_HOME:-"$HOME/.cargo"}}}
target=${CARGO_TARGET_DIR:-"$PWD/target"}
# Build everything first. A tool refuses the runtime of another version, so the
# time between the first and the last new file has to be short. Each package is
# built alone, as cargo install does it, and that finds it finished below.
for package in finch-rt finch-pkg finchc finch-lsp; do
    cargo build --locked --release --target-dir "$target" -p "$package"
done
mkdir -p "$prefix/lib"
prefix=$(cd "$prefix" && pwd)
# Publish a complete library even if an editor is building at the same time.
archive=$(mktemp "$prefix/lib/.libfinch_rt.XXXXXXXX")
trap 'rm -f "$archive"' EXIT
install -m 644 "$target/release/libfinch_rt.a" "$archive"
mv -f "$archive" "$prefix/lib/libfinch_rt.a"

for package in finch-pkg finchc finch-lsp; do
    cargo install --locked --root "$prefix" --target-dir "$target" --path "crates/$package"
done
# Exercise both drivers away from the source tree. A compiler-only
# installation can otherwise pass --version and borrow this checkout's
# runtime until someone runs their first project in a different directory.
(
    unset FINCH_RT_LIB
    probe=$(mktemp -d "${TMPDIR:-/tmp}/finch-install.XXXXXXXX")
    trap 'rm -rf "$probe"' EXIT
    cp examples/hello_42.finch "$probe/answer.finch"
    cd "$probe"
    "$prefix/bin/finch" new smoke
    cp answer.finch smoke/src/main.finch
    check_finch_answer() {
        output=$("$@")
        if [ "$output" != 42 ]; then
            printf 'Finch check failed for %s. Expected 42, got %s\n' "$1" "$output" >&2
            exit 1
        fi
    }
    check_finch_answer "$prefix/bin/finchc" run answer.finch
    check_finch_answer "$prefix/bin/finch" run --manifest-path smoke/finch.toml
)
printf 'Installed Finch in %s/bin and its runtime in %s/lib\n' "$prefix" "$prefix"
