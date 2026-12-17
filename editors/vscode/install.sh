#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
EXT_ID="finch-lang.finch-lang-0.1.0"

INSTALL_LSP=1

usage() {
    cat <<'EOF'
Install Finch syntax highlighting, Markdown fenced-block highlighting, official
Finch bird icons, and finch-lsp integration for VS Code (and compatible editors).

Usage:
  ./editors/vscode/install.sh [--no-lsp] [--help]

Options:
  (default)     Install the Finch VS Code extension into
                ~/.vscode/extensions/finch-lang.finch-lang-0.1.0 (plus
                ~/.vscode-insiders/extensions, ~/.cursor/extensions, and
                ~/.vscodium/extensions when those editor directories exist),
                and build + install finch-lsp when crates/finch-lsp/Cargo.toml
                is present.
  --no-lsp      Skip building and installing the finch-lsp binary even if
                crates/finch-lsp/Cargo.toml is present.
  -h, --help    Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-lsp)
            INSTALL_LSP=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

REQUIRED_FILES=(
    "package.json"
    "language-configuration.json"
    "extension.js"
    "lsp-client.js"
    "README.md"
)
REQUIRED_DIRS=(
    "syntaxes"
    "icons"
)

for f in "${REQUIRED_FILES[@]}"; do
    if [[ ! -f "$SCRIPT_DIR/$f" ]]; then
        echo "Missing required extension file: $SCRIPT_DIR/$f" >&2
        exit 1
    fi
done
for d in "${REQUIRED_DIRS[@]}"; do
    if [[ ! -d "$SCRIPT_DIR/$d" ]]; then
        echo "Missing required extension directory: $SCRIPT_DIR/$d" >&2
        exit 1
    fi
done

install_extension_into() {
    local extensions_root="$1"
    local dest="$extensions_root/$EXT_ID"
    local tmp_dir="$extensions_root/.${EXT_ID}.tmp.$$"

    mkdir -p "$extensions_root"
    rm -rf "$tmp_dir"
    mkdir -p "$tmp_dir"

    for f in "${REQUIRED_FILES[@]}"; do
        cp "$SCRIPT_DIR/$f" "$tmp_dir/$f"
    done
    for d in "${REQUIRED_DIRS[@]}"; do
        cp -R "$SCRIPT_DIR/$d" "$tmp_dir/$d"
    done

    rm -rf "$dest"
    mv "$tmp_dir" "$dest"
    echo "Installed Finch VS Code extension: $dest"
}

install_finch_lsp() {
    if [[ "$INSTALL_LSP" -ne 1 ]]; then
        return 0
    fi
    local lsp_manifest="$REPO_ROOT/crates/finch-lsp/Cargo.toml"
    if [[ ! -f "$lsp_manifest" ]]; then
        return 0
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        echo "Note: crates/finch-lsp found, but cargo is not in PATH; skipping finch-lsp binary build."
        return 0
    fi

    echo "Building finch-lsp (release)..."
    if ! (cd "$REPO_ROOT" && cargo build --release -p finch-lsp); then
        echo "Warning: Failed to build finch-lsp; skipping finch-lsp binary install." >&2
        return 0
    fi

    local built_bin="$REPO_ROOT/target/release/finch-lsp"
    if [[ ! -x "$built_bin" ]]; then
        echo "Warning: Expected built binary at $built_bin; skipping finch-lsp binary install." >&2
        return 0
    fi

    local bin_dir
    if [[ -d "$HOME/.cargo/bin" ]]; then
        bin_dir="$HOME/.cargo/bin"
    else
        bin_dir="$HOME/.local/bin"
        mkdir -p "$bin_dir"
    fi

    local dest_bin="$bin_dir/finch-lsp"
    local tmp_bin="${dest_bin}.tmp.$$"
    cp "$built_bin" "$tmp_bin"
    chmod 0755 "$tmp_bin"
    mv "$tmp_bin" "$dest_bin"
    echo "Installed finch-lsp binary: $dest_bin"
}

# Always install into standard VS Code extensions directory.
install_extension_into "$HOME/.vscode/extensions"

# Also install into VS Code Insiders, Cursor, and VSCodium when present.
for variant_root in "$HOME/.vscode-insiders" "$HOME/.cursor" "$HOME/.vscodium"; do
    if [[ -d "$variant_root" ]]; then
        install_extension_into "$variant_root/extensions"
    fi
done

install_finch_lsp

echo "Done. Reload VS Code (Developer: Reload Window) to activate Finch."
