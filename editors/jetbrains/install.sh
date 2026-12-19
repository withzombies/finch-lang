#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BUNDLE_SRC="$SCRIPT_DIR/finch.tmbundle"
FILETYPE_SRC="$SCRIPT_DIR/filetypes/Finch.xml"

MODE="textmate"
INSTALL_PLUGIN=1
INSTALL_LSP=1

usage() {
    cat <<'EOF'
Build and install the native Finch plugin for RustRover and IntelliJ IDEA
2026.3+. Older profiles receive TextMate syntax support.

Usage:
  ./editors/jetbrains/install.sh [--filetype-xml] [--no-plugin] [--no-lsp] [--help]

Options:
  (default)        Install the plugin in supported local IDE profiles and build
                   finch-lsp. Install the Finch CLI separately for build/run.
  --no-plugin      Register only the TextMate syntax bundle in every profile.
  --filetype-xml   Use the custom file type fallback instead of plugin/TextMate.
  --no-lsp         Skip the finch-lsp build and installation.
  -h, --help       Print help.

Set FINCH_JETBRAINS_IDE_LIB to choose a particular IDE lib/ directory.
Run ./editors/jetbrains/build.py for a standalone ZIP with no profile changes.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --filetype-xml)
            MODE="filetype-xml"
            INSTALL_PLUGIN=0
            shift
            ;;
        --no-plugin)
            INSTALL_PLUGIN=0
            shift
            ;;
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

OS_NAME="$(uname -s)"
case "$OS_NAME" in
    Darwin)
        JB_CONFIG_ROOT="$HOME/Library/Application Support/JetBrains"
        JB_DATA_ROOT="$JB_CONFIG_ROOT"
        BUNDLE_DEST="$JB_CONFIG_ROOT/finch.tmbundle"
        ;;
    Linux)
        JB_CONFIG_ROOT="${XDG_CONFIG_HOME:-$HOME/.config}/JetBrains"
        JB_DATA_ROOT="${XDG_DATA_HOME:-$HOME/.local/share}/JetBrains"
        BUNDLE_DEST="$JB_DATA_ROOT/finch.tmbundle"
        ;;
    *)
        echo "Unsupported OS: $OS_NAME (supported: macOS, Linux)" >&2
        exit 1
        ;;
esac

# Discover versioned RustRover*, IntelliJIdea*, and IdeaIC* config profiles
# (excluding case-insensitive metadata folders such as Rustrover/ or Idea/).
PROFILES=()
if [[ -d "$JB_CONFIG_ROOT" ]]; then
    while IFS= read -r entry; do
        [[ -z "$entry" ]] && continue
        PROFILES+=("$entry")
    done < <(
        python3 - "$JB_CONFIG_ROOT" <<'PY'
import os, re, sys
root = sys.argv[1]
pat = re.compile(r'^(RustRover|IntelliJIdea|IdeaIC)[0-9]')
for name in sorted(os.listdir(root)):
    full = os.path.join(root, name)
    if os.path.isdir(full) and pat.match(name):
        print(full)
PY
    )
fi

TMP_BUILD_DIR=""
cleanup() {
    if [[ -n "$TMP_BUILD_DIR" && -d "$TMP_BUILD_DIR" ]]; then
        rm -rf "$TMP_BUILD_DIR"
    fi
}
trap cleanup EXIT

install_jetbrains_plugin() {
    if [[ "$INSTALL_PLUGIN" -ne 1 || ${#PROFILES[@]} -eq 0 ]]; then
        return
    fi

    local profile profile_name plugin_lib_dir jar_out target_jar
    local fallback=()
    for profile in "${PROFILES[@]}"; do
        profile_name="$(basename "$profile")"
        if [[ ! "$profile_name" =~ ([0-9]{4})\.([0-9]+) ]] ||
           (( BASH_REMATCH[1] < 2026 || (BASH_REMATCH[1] == 2026 && BASH_REMATCH[2] < 3) )); then
            fallback+=("$profile")
            continue
        fi
        if [[ -z "$TMP_BUILD_DIR" ]]; then
            TMP_BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/finch-jetbrains-plugin.XXXXXX")"
            jar_out="$TMP_BUILD_DIR/finch-jetbrains.jar"
            python3 "$SCRIPT_DIR/build.py" --output "$jar_out"
        fi
        if [[ "$OS_NAME" == "Darwin" ]]; then
            plugin_lib_dir="$profile/plugins/finch-jetbrains/lib"
        else
            plugin_lib_dir="$JB_DATA_ROOT/$profile_name/finch-jetbrains/lib"
        fi
        mkdir -p "$plugin_lib_dir"
        target_jar="$plugin_lib_dir/finch-jetbrains.jar"
        cp "$jar_out" "$target_jar.tmp.$$"
        mv "$target_jar.tmp.$$" "$target_jar"
        echo "Installed Finch language plugin: $target_jar"
        if [[ -f "$profile/filetypes/Finch.xml" ]]; then
            echo "Note: remove the custom Finch file association if it overrides the language plugin." >&2
        fi
    done
    # Keep older profiles working. Never register two new associations.
    PROFILES=()
    if [[ ${#fallback[@]} -gt 0 ]]; then
        PROFILES=("${fallback[@]}")
    fi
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

if [[ "$MODE" == "filetype-xml" ]]; then
    if [[ ! -f "$FILETYPE_SRC" ]]; then
        echo "Missing Custom FileType XML: $FILETYPE_SRC" >&2
        exit 1
    fi
    if [[ ${#PROFILES[@]} -eq 0 ]]; then
        echo "No RustRover*, IntelliJIdea*, or IdeaIC* profile directories found under:"
        echo "  $JB_CONFIG_ROOT"
        echo "Copy $FILETYPE_SRC into <IDE config dir>/filetypes/Finch.xml once your IDE has been launched."
        install_finch_lsp
        exit 0
    fi
    for profile in "${PROFILES[@]}"; do
        mkdir -p "$profile/filetypes"
        cp "$FILETYPE_SRC" "$profile/filetypes/Finch.xml"
        echo "Installed Custom FileType XML: $profile/filetypes/Finch.xml"
    done
    install_finch_lsp
    echo "Done. Restart your JetBrains IDE to apply Custom FileType highlighting."
    exit 0
fi

install_jetbrains_plugin
if [[ -n "$TMP_BUILD_DIR" && ${#PROFILES[@]} -eq 0 ]]; then
    install_finch_lsp
    echo "Done. Restart your JetBrains IDE to load Finch."
    exit 0
fi

# TextMate fallback for older IDEs or an explicit --no-plugin request.
if [[ ! -d "$BUNDLE_SRC" ]]; then
    echo "Missing TextMate bundle source: $BUNDLE_SRC" >&2
    exit 1
fi

mkdir -p "$BUNDLE_DEST"
cp -R "$BUNDLE_SRC/." "$BUNDLE_DEST/"
echo "Installed TextMate bundle: $BUNDLE_DEST"

if [[ ${#PROFILES[@]} -eq 0 ]]; then
    echo "No RustRover*, IntelliJIdea*, or IdeaIC* profile directories found under:"
    echo "  $JB_CONFIG_ROOT"
    echo "The bundle is installed at $BUNDLE_DEST."
    echo "Re-run this script after launching your IDE, or add it via:"
    echo "  Settings > Editor > TextMate Bundles > +"
    install_finch_lsp
    exit 0
fi

for profile in "${PROFILES[@]}"; do
    mkdir -p "$profile/options"
    TEXTMATE_XML="$profile/options/textmate.xml"
    PROFILE_NAME="$(basename "$profile")"

    if [[ -f "$profile/filetypes/Finch.xml" ]]; then
        echo "Note: $profile/filetypes/Finch.xml exists and may shadow the TextMate bundle." >&2
    fi

    python3 - "$TEXTMATE_XML" "$BUNDLE_DEST" "$PROFILE_NAME" <<'PY'
import json
import os
import re
import sys
import tempfile
import xml.etree.ElementTree as ET

xml_path, bundle_path, profile_name = sys.argv[1], sys.argv[2], sys.argv[3]
bundle_key = bundle_path.replace("\\", "/")
bundle_name = "Finch"


def is_modern_version(name: str) -> bool:
    """JetBrains 2025.3+ stores TextMateUserBundlesSettings as JSON-in-CDATA."""
    m = re.search(r'(\d{4})\.(\d+)', name)
    if not m:
        return True
    return (int(m.group(1)), int(m.group(2))) >= (2025, 3)


def parse_existing(path: str):
    if not os.path.exists(path):
        return None, []
    tree = ET.parse(path)
    root = tree.getroot()
    if root.tag != "application":
        raise ValueError(f"Unexpected root tag <{root.tag}> in {path}")
    target = None
    others = []
    for child in list(root):
        if child.tag == "component" and child.attrib.get("name") == "TextMateUserBundlesSettings":
            target = child
        else:
            others.append(child)
    return target, others


def component_uses_json(comp) -> bool:
    if comp is None:
        return is_modern_version(profile_name)
    if len(comp) == 0:
        text = (comp.text or "").strip()
        if text == "" or text.startswith("{"):
            return True
    return False


def update_legacy_component(comp):
    if comp is None:
        comp = ET.Element("component", {"name": "TextMateUserBundlesSettings"})

    bundles_opt = None
    for child in comp:
        if child.tag == "option" and child.attrib.get("name") == "bundles":
            bundles_opt = child
            break
    if bundles_opt is None:
        bundles_opt = ET.SubElement(comp, "option", {"name": "bundles"})

    map_el = bundles_opt.find("map")
    if map_el is None:
        map_el = ET.SubElement(bundles_opt, "map")

    entry_el = None
    for child in map_el:
        if child.tag == "entry" and child.attrib.get("key") == bundle_key:
            entry_el = child
            break
    if entry_el is None:
        entry_el = ET.SubElement(map_el, "entry", {"key": bundle_key})
    else:
        entry_el.clear()
        entry_el.attrib["key"] = bundle_key

    val_el = ET.SubElement(entry_el, "value")
    bean_el = ET.SubElement(val_el, "BundleConfigBean")
    ET.SubElement(bean_el, "option", {"name": "enabled", "value": "true"})
    ET.SubElement(bean_el, "option", {"name": "name", "value": bundle_name})
    ET.SubElement(bean_el, "option", {"name": "path", "value": bundle_key})
    return comp


def indent_xml(elem, level=0):
    i = "\n" + "  " * level
    if len(elem):
        if not elem.text or not elem.text.strip():
            elem.text = i + "  "
        for child in elem:
            indent_xml(child, level + 1)
            if not child.tail or not child.tail.strip():
                child.tail = i + "  "
        if not elem[-1].tail or not elem[-1].tail.strip():
            elem[-1].tail = i
    else:
        if level and (not elem.tail or not elem.tail.strip()):
            elem.tail = i


target, others = parse_existing(xml_path)
use_json = component_uses_json(target)

if use_json:
    raw = (target.text or "").strip() if target is not None else ""
    data = json.loads(raw) if raw else {}
    if not isinstance(data, dict):
        raise ValueError(f"Expected JSON object in {xml_path}")
    bundles = data.get("bundles")
    if not isinstance(bundles, dict):
        bundles = {}
        data["bundles"] = bundles
    bundles[bundle_key] = {"name": bundle_name, "enabled": True}
    payload = json.dumps(data, ensure_ascii=False, separators=(",", ":")).replace("]]>", "]]\\u003e")

    lines = ["<application>"]
    for other in others:
        indent_xml(other, 1)
        lines.append("  " + ET.tostring(other, encoding="unicode").strip())
    lines.append(f'  <component name="TextMateUserBundlesSettings"><![CDATA[{payload}]]></component>')
    lines.append("</application>")
    output = "\n".join(lines) + "\n"
else:
    root = ET.Element("application")
    for other in others:
        root.append(other)
    root.append(update_legacy_component(target))
    indent_xml(root, 0)
    output = ET.tostring(root, encoding="unicode") + "\n"

# Validate generated XML before writing
ET.fromstring(output)

dir_name = os.path.dirname(xml_path)
fd, tmp_path = tempfile.mkstemp(prefix=".textmate.xml.", dir=dir_name)
try:
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(output)
    os.replace(tmp_path, xml_path)
finally:
    if os.path.exists(tmp_path):
        os.unlink(tmp_path)
PY

    echo "Registered Finch bundle in: $TEXTMATE_XML"
done

install_finch_lsp

echo "Done. Restart your JetBrains IDE (or reload Settings > Editor > TextMate Bundles) to activate."
