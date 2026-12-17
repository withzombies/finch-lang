#!/usr/bin/env bash
set -euo pipefail

# Fast-path for mdBook's renderer support probe (`<cmd> supports <renderer>`).
if [[ "${1:-}" == "supports" ]]; then
    exit 0
fi

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RELEASE_BIN="$REPO_ROOT/target/release/finchc"
DEBUG_BIN="$REPO_ROOT/target/debug/finchc"

FINCHC_BIN=""
if [[ -x "$RELEASE_BIN" && -x "$DEBUG_BIN" ]]; then
    if [[ "$RELEASE_BIN" -nt "$DEBUG_BIN" ]]; then
        FINCHC_BIN="$RELEASE_BIN"
    else
        FINCHC_BIN="$DEBUG_BIN"
    fi
elif [[ -x "$RELEASE_BIN" ]]; then
    FINCHC_BIN="$RELEASE_BIN"
elif [[ -x "$DEBUG_BIN" ]]; then
    FINCHC_BIN="$DEBUG_BIN"
elif command -v finchc >/dev/null 2>&1; then
    FINCHC_BIN="$(command -v finchc)"
fi

if [[ -n "$FINCHC_BIN" ]]; then
    exec "$FINCHC_BIN" doctest --mdbook-preprocessor "$@"
fi

exec cargo run --quiet --manifest-path "$REPO_ROOT/Cargo.toml" -p finchc -- doctest --mdbook-preprocessor "$@"
