#!/usr/bin/env bash
set -euo pipefail

# mdBook probes renderer support before sending the book on stdin.
if [[ "${1:-}" == "supports" ]]; then
    exit 0
fi

# The compiler embeds the standard library with include_str!. Cargo checks
# those dependencies even when a previously installed compiler is on PATH.
# Keep stdout exclusively for the mdBook JSON protocol.
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exec cargo run --quiet --locked --release --manifest-path "$REPO_ROOT/Cargo.toml" \
    -p finchc -- doctest --mdbook-preprocessor "$@"
