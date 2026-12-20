#!/usr/bin/env bash
# Build in an amd64 container, then check the archive with no network or host
# mounts. A tar stream also works with a Colima guest started with --mount none.
set -euo pipefail

usage() {
    echo "Usage: $0 [--from-release path/to/Linux-Cargo-release-directory]"
}

release=
mode=source
case "${1:-}" in
    --help) usage; exit 0 ;;
    --from-release)
        if [[ $# != 2 ]]; then usage >&2; exit 2; fi
        mode=prebuilt
        release=$(cd "$2" && pwd)
        ;;
    "") ;;
    *) usage >&2; exit 2 ;;
esac
cd "$(dirname "$0")/.."
export COPYFILE_DISABLE=1
# The portable tar format omits host-specific extended attributes.
image="${FINCH_LINUX_X64_IMAGE:-rust:1.95.0-bookworm}"
cache="${FINCH_X64_CACHE:-finch-linux-x64}"
runner=(docker run --rm -i --platform linux/amd64 --workdir /work
        --cap-drop ALL --security-opt no-new-privileges=true --ulimit core=0)

inputs() {
    if [[ -n "$release" ]]; then
        tar --format=ustar -cf - LICENSE scripts/package-finch.sh scripts/test-finch-package.sh \
            scripts/verify-x64-asm.sh crates/finch-rt/src/sched/asm_verify_x64.rs \
            examples/*.finch -C "$release" finch finchc finch-lsp libfinch_rt.a
    else
        # Only tracked project files. Never copy .git, target or local settings.
        git ls-files -z -- Cargo.toml Cargo.lock LICENSE crates stdlib scripts examples guide |
            tar --format=ustar -cf - --null -T -
    fi
}

if [[ -z "$release" ]]; then
    runner+=(-v "$cache-registry:/usr/local/cargo/registry"
             -v "$cache-cargo:/build" -e CARGO_TARGET_DIR=/build
             -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0)
    # Only the dependency download needs the network. Use a warm registry
    # and CARGO_NET_OFFLINE=true for completely offline verification.
    if [[ "${CARGO_NET_OFFLINE:-false}" != true ]]; then
        inputs | "${runner[@]}" "$image" bash -ec '
            tar --no-same-owner -xf -
            cargo fetch --locked --target x86_64-unknown-linux-gnu
        '
    fi
fi

out=target/dist
mkdir -p "$out"
stage=$(mktemp -d "$out/.linux-x64.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
# The quoted program is expanded inside the container.
# shellcheck disable=SC2016
inputs | "${runner[@]}" --network none -e CARGO_NET_OFFLINE=true "$image" bash -ec '
    set -o pipefail
    # Reserve stdout for the two verified distribution files.
    {
        tar --no-same-owner -xf -
        test "$(uname -m)" = x86_64
        uname -sm
        if [[ "$1" == source ]]; then
            rustc -vV | grep "^host: x86_64-unknown-linux-gnu$"
            cargo build --locked --release -p finch-pkg -p finchc -p finch-rt -p finch-lsp
            # Exercise registration and rearming even if this guest allows io_uring.
            cargo test --locked -p finch-rt --lib epoll_tests::
            ./scripts/verify-asm.sh
            release=/build/release
        else
            release=/work
            ./scripts/verify-x64-asm.sh "$release/libfinch_rt.a"
        fi
        ./scripts/package-finch.sh "$release" /dist
        ./scripts/test-finch-package.sh /dist/finch-linux-x64.tar.gz
    } >&2
    tar -C /dist -cf - finch-linux-x64.tar.gz finch-linux-x64.tar.gz.sha256
' finch-x64 "$mode" |
    tar -C "$stage" -xf - finch-linux-x64.tar.gz finch-linux-x64.tar.gz.sha256
mv "$stage"/finch-linux-x64.tar.gz{,.sha256} "$out/"
echo "Verified $out/finch-linux-x64.tar.gz"
