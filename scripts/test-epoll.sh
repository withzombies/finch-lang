#!/usr/bin/env bash
# Run real Linux workloads with ring creation disabled inside Finch.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$(uname -s)" != Linux ]]; then
    echo "test-epoll.sh requires Linux and strace" >&2
    exit 1
fi
command -v strace >/dev/null
export PATH="$PWD/target/release:$PATH"

# Keep both the runtime and the relinked fixture out of the normal build.
# Package tests later in the same job must still exercise ring discovery.
cargo build --release --locked -p finch-pkg -p finchc
build="$PWD/target/test-epoll"
options=(--release --locked -p finch-rt --target-dir "$build" --features test-epoll)
cargo build "${options[@]}"
cargo test "${options[@]}" --no-fail-fast -- --test-threads=2
runtime="$build/release/libfinch_rt.a"

# Keep the relative dependency on crates/finch-runtime in the adapter.
source_dir=stress/rust_callbacks/profile
work=$(mktemp -d "$PWD/stress/rust_callbacks/.epoll.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/callbacks"
cp -R "$source_dir"/{finch.toml,src} "$work/"
cp -R "$source_dir"/callbacks/{Cargo.toml,src} "$work/callbacks/"
finch build --manifest-path "$work/finch.toml" --release --runtime-lib "$runtime"
fixture="$work/target/release/runtime_profile"

# No fault injection. A single io_uring syscall in this process tree fails
# the check, even if the runtime would otherwise recover and use epoll.
profile=(python3 -I scripts/profile-runtime.py --executable "$fixture")
"${profile[@]}" --no-trace
"${profile[@]}" --no-trace --suite bursts
cpu=$(python3 -I -c 'import os; print(min(os.sched_getaffinity(0)))')
for suite in scopes io; do
    taskset -c "$cpu" "${profile[@]}" --no-trace --suite "$suite" --repeat 3
done
"${profile[@]}" --expect-backend epoll --check --stack-check \
    --json target/runtime-trace-epoll-direct.json
"${profile[@]}" --expect-backend epoll --check --stack-check --suite bursts \
    --json target/runtime-trace-epoll-direct-bursts.json

for module in io fs tasks sync streams process dns http tls websocket; do
    finchc test "stdlib/$module" --release --no-cache --runtime-lib "$runtime"
done
for case in socket_handoff cancellation_boundaries resource_lifetimes; do
    finchc run "stress/$case.finch" --release --no-cache --runtime-lib "$runtime"
done
