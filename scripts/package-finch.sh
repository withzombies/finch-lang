#!/usr/bin/env bash
# Package an already-built native release. No Cargo, installation or network.
set -euo pipefail

if [[ $# -gt 2 || ${1:-} == --help ]]; then
    echo "Usage: $0 [cargo-release-directory] [output-directory]" >&2
    [[ ${1:-} == --help ]] && exit 0
    exit 2
fi

repo=$(cd "$(dirname "$0")/.." && pwd -P)
release=${1:-${CARGO_TARGET_DIR:-$repo/target}/release}
output=${2:-$repo/target/dist}
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)               name=finch-macos-arm64 ;;
    Linux-aarch64|Linux-arm64)  name=finch-linux-arm64 ;;
    Linux-x86_64)               name=finch-linux-x64 ;;
    *) echo "Unsupported Finch host: $(uname -sm)" >&2; exit 1 ;;
esac

for required in finch finchc finch-lsp libfinch_rt.a; do
    if [[ ! -f "$release/$required" || ! -s "$release/$required" ]]; then
        echo "Missing or empty release file: $release/$required" >&2
        echo "Build finch-pkg, finchc, finch-lsp and finch-rt in release mode first." >&2
        exit 1
    fi
done

# Start with an empty directory. A Cargo target can contain old binaries,
# build logs, dependency sources and other files that must stay on the builder.
umask 022
mkdir -p "$output"
stage=$(mktemp -d "$output/.finch-package.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
prefix="$stage/$name"
mkdir -p "$prefix/bin" "$prefix/lib"
for tool in finch finchc finch-lsp; do
    install -m 755 "$release/$tool" "$prefix/bin/$tool"
done
install -m 644 "$release/libfinch_rt.a" "$prefix/lib/libfinch_rt.a"
install -m 644 "$repo/LICENSE" "$prefix/LICENSE"
cat > "$prefix/README.txt" <<'EOF'
Finch native toolchain

Keep bin/ and lib/ together. Move this directory wherever you want to
install Finch. From inside it, run these commands in your shell.

    export PATH="$PWD/bin:$PATH"
    unset FINCH_RT_LIB
    finchc --version

In a directory where you can create a project, try the following.

    finch new hello
    cd hello
    finch run

For a standalone file, use finchc run example.finch. Configure your
editor to start bin/finch-lsp --stdio from this installation.

Native linking requires a C compiler and linker. On macOS install the
Xcode Command Line Tools. On Linux install the development libraries
for SQLite, libcurl and zlib. Projects that wrap Rust crates also need
Rust and Cargo.

On Linux, Finch uses io_uring when permitted. If it is unavailable,
Finch uses epoll for sockets and a pool of blocking workers for files.
EOF

# Avoid host-specific tar flags and keep builder names, xattrs and timestamps
# out of the bundle. Both sha256sum -c and shasum -a 256 -c read the sidecar.
(
    cd "$stage"
    python3 -I - "$name" <<'PY'
import gzip
import hashlib
from pathlib import Path
import sys
import tarfile


def portable(member):
    member.uname = member.gname = ""
    member.uid = member.gid = member.mtime = 0
    return member


name = sys.argv[1]
archive = Path(name + ".tar.gz")
with gzip.GzipFile(str(archive), "wb", compresslevel=6, mtime=0) as compressed:
    with tarfile.open(fileobj=compressed, mode="w") as bundle:
        bundle.add(name, filter=portable)

digest = hashlib.sha256(archive.read_bytes()).hexdigest()
Path(f"{archive}.sha256").write_text(f"{digest}  {archive}\n", encoding="ascii")
PY
)
mv -f "$stage/$name.tar.gz" "$stage/$name.tar.gz.sha256" "$output/"
printf 'Packaged %s/%s.tar.gz\n' "$output" "$name"
