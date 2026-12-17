#!/usr/bin/env bash
set -euo pipefail

# Fast, cached Linux arm64 (aarch64-unknown-linux-gnu) build & verification
# script running inside Colima/Docker with persistent Cargo cache volumes
# (never clobbering host ./target).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
IMAGE="${FINCH_LINUX_IMAGE:-finch-linux-arm64:dev}"
DOCKERFILE="${REPO_ROOT}/docker/Dockerfile.linux-arm64"
SKIP_LIVE="${FINCH_LINUX_SKIP_LIVE:-0}"

echo "==> [1/4] Checking Colima / Docker linux/arm64..."
if ! command -v docker >/dev/null 2>&1; then
    echo "ERROR: docker CLI not found. Start Colima/Docker and retry." >&2
    exit 1
fi
if ! docker info >/dev/null 2>&1; then
    echo "ERROR: Docker daemon is not reachable. Start Colima (e.g. 'colima start') and retry." >&2
    exit 1
fi
DOCKER_ARCH="$(docker info --format '{{.Architecture}}')"
DOCKER_KERNEL="$(docker info --format '{{.KernelVersion}}')"
echo "    Docker arch=${DOCKER_ARCH} kernel=${DOCKER_KERNEL}"

if ! docker image inspect "${IMAGE}" >/dev/null 2>&1 || [[ "${FINCH_LINUX_REBUILD_IMAGE:-0}" == "1" ]]; then
    echo "==> Building Docker image ${IMAGE} from ${DOCKERFILE}..."
    docker build --platform linux/arm64 -f "${DOCKERFILE}" -t "${IMAGE}" "${REPO_ROOT}/docker"
fi

echo "==> [2/4] Ensuring persistent Cargo cache volumes..."
docker volume create finch-linux-cargo-registry >/dev/null
docker volume create finch-linux-cargo-git >/dev/null
docker volume create finch-linux-target >/dev/null
# Ensure mount point exists on host so mounting `finch-linux-target` over
# `/work/target` cleanly shadows macOS `./target` without ever modifying it.
mkdir -p "${REPO_ROOT}/target"

echo "==> [3/4] Probing io_uring_setup availability under Docker seccomp..."
PROBE_CMD='cat <<EOF > /tmp/io_uring_probe.c
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
int main(void) {
    char params[120];
    memset(params, 0, sizeof(params));
    long fd = syscall(SYS_io_uring_setup, 4, params);
    if (fd >= 0) {
        close((int)fd);
        return 0;
    }
    fprintf(stderr, "io_uring_setup failed: errno=%d (%s)\n", errno, strerror(errno));
    return 1;
}
EOF
cc /tmp/io_uring_probe.c -o /tmp/io_uring_probe && /tmp/io_uring_probe'

SECCOMP_ARGS=()
if docker run --rm --platform linux/arm64 "${IMAGE}" sh -c "${PROBE_CMD}" >/dev/null 2>&1; then
    echo "    seccomp=default: io_uring_setup ALLOWED"
elif docker run --rm --platform linux/arm64 --security-opt seccomp=unconfined "${IMAGE}" sh -c "${PROBE_CMD}"; then
    SECCOMP_ARGS=(--security-opt seccomp=unconfined)
    echo "    seccomp=default blocked io_uring_setup; using --security-opt seccomp=unconfined (io_uring_setup ALLOWED)"
else
    echo "ERROR: io_uring_setup is unavailable even with seccomp=unconfined on kernel ${DOCKER_KERNEL}." >&2
    exit 1
fi

echo "==> [4/4] Running Linux arm64 clippy, tests, ELF compilation & web_archiver..."
docker run --rm --platform linux/arm64 "${SECCOMP_ARGS[@]}" \
    -v "${REPO_ROOT}:/work" \
    -v finch-linux-cargo-registry:/usr/local/cargo/registry \
    -v finch-linux-cargo-git:/usr/local/cargo/git \
    -v finch-linux-target:/work/target \
    -w /work \
    -e CARGO_TARGET_DIR=/work/target \
    -e FINCH_LINUX_SKIP_LIVE="${SKIP_LIVE}" \
    -e RUST_BACKTRACE=1 \
    "${IMAGE}" bash -euo pipefail -c '
echo "--- Environment ---"
uname -a
rustc --version
cargo --version

echo "--- Clippy (--workspace --all-targets -- -D warnings) ---"
cargo clippy --workspace --all-targets -- -D warnings

echo "--- Building finch-rt (staticlib), finchc, finch, and finch-lsp binaries ---"
cargo build -p finch-rt -p finchc -p finch-pkg -p finch-lsp
export FINCH_RT_LIB=/work/target/debug/libfinch_rt.a
FINCHC=/work/target/debug/finchc
FINCH=/work/target/debug/finch

echo "--- Workspace tests (cargo test --workspace) ---"
TEST_EXTRA_ARGS=()
if ! command -v mdbook >/dev/null 2>&1; then
    echo "    (mdbook not installed in container; skipping mdbook_build_fails_on_invalid_finch_block_and_succeeds_on_valid_book)"
    TEST_EXTRA_ARGS+=(--skip mdbook_build_fails_on_invalid_finch_block_and_succeeds_on_valid_book)
fi
cargo test --workspace -- "${TEST_EXTRA_ARGS[@]}"

OUT_DIR=/tmp/finch-elf-verify
rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}"
trap "rm -rf ${OUT_DIR}" EXIT

echo "--- Compiling standalone Linux arm64 ELF binaries ---"
for ex in hello_42 greenthread_fanout doh_dns_racer; do
    echo "  * building examples/${ex}.finch"
    "${FINCHC}" build "examples/${ex}.finch" -o "${OUT_DIR}/${ex}" --no-cache
    file "${OUT_DIR}/${ex}"
    readelf -h "${OUT_DIR}/${ex}" | grep -E "Class:|Data:|Machine:"
done

echo "--- Running hello_42 & greenthread_fanout ---"
HELLO_OUT="$("${OUT_DIR}/hello_42")"
echo "  hello_42 output: ${HELLO_OUT}"
test "${HELLO_OUT}" = "42"

"${OUT_DIR}/greenthread_fanout" >/dev/null
echo "  greenthread_fanout: OK"

echo "--- Testing & building examples/web_archiver ---"
cp -R /work/examples/web_archiver "${OUT_DIR}/web_archiver"
"${FINCH}" test --manifest-path "${OUT_DIR}/web_archiver/finch.toml"
"${FINCH}" build --manifest-path "${OUT_DIR}/web_archiver/finch.toml"
WEB_BIN="${OUT_DIR}/web_archiver/target/debug/web_archiver"
if [[ -f "${WEB_BIN}" ]]; then
    file "${WEB_BIN}"
    readelf -h "${WEB_BIN}" | grep -E "Class:|Data:|Machine:"
    "${WEB_BIN}" --help
fi

if [[ "${FINCH_LINUX_SKIP_LIVE}" != "1" ]]; then
    echo "--- Running web_archiver live on Linux arm64 ---"
    SNAP_DIR="${OUT_DIR}/iana-snap"
    "${FINCH}" run --manifest-path "${OUT_DIR}/web_archiver/finch.toml" -- \
        https://www.iana.org/domains/reserved --out "${SNAP_DIR}" --max-pages 4 --max-depth 1 --concurrency 4 --gzip
    test -f "${SNAP_DIR}/manifest.json"
    test -f "${SNAP_DIR}/manifest.sqlite"
    sqlite3 "${SNAP_DIR}/manifest.sqlite" "SELECT count(*) FROM archived_entries;" 2>/dev/null \
        || sqlite3 "${SNAP_DIR}/manifest.sqlite" ".tables"
else
    echo "--- Skipping live network web_archiver run (FINCH_LINUX_SKIP_LIVE=1) ---"
fi

echo "==> Linux arm64 Colima verification PASSED!"
'
