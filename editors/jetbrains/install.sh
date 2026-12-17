#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUNDLE_SRC="$SCRIPT_DIR/finch.tmbundle"
FILETYPE_SRC="$SCRIPT_DIR/filetypes/Finch.xml"

MODE="textmate"

usage() {
    cat <<'EOF'
Install Finch syntax highlighting for JetBrains IDEs (RustRover, IntelliJ IDEA).

Usage:
  ./editors/jetbrains/install.sh [--filetype-xml] [--help]

Options:
  (default)        Install finch.tmbundle and register it in options/textmate.xml
                   for every detected RustRover*, IntelliJIdea*, and IdeaIC* profile.
  --filetype-xml   Install filetypes/Finch.xml instead of the TextMate bundle
                   (fallback for IDEs where the TextMate Bundles plugin is disabled).
  -h, --help       Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --filetype-xml)
            MODE="filetype-xml"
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
        BUNDLE_DEST="$JB_CONFIG_ROOT/finch.tmbundle"
        ;;
    Linux)
        JB_CONFIG_ROOT="${XDG_CONFIG_HOME:-$HOME/.config}/JetBrains"
        BUNDLE_DEST="${XDG_DATA_HOME:-$HOME/.local/share}/JetBrains/finch.tmbundle"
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

if [[ "$MODE" == "filetype-xml" ]]; then
    if [[ ! -f "$FILETYPE_SRC" ]]; then
        echo "Missing Custom FileType XML: $FILETYPE_SRC" >&2
        exit 1
    fi
    if [[ ${#PROFILES[@]} -eq 0 ]]; then
        echo "No RustRover*, IntelliJIdea*, or IdeaIC* profile directories found under:"
        echo "  $JB_CONFIG_ROOT"
        echo "Copy $FILETYPE_SRC into <IDE config dir>/filetypes/Finch.xml once your IDE has been launched."
        exit 0
    fi
    for profile in "${PROFILES[@]}"; do
        mkdir -p "$profile/filetypes"
        cp "$FILETYPE_SRC" "$profile/filetypes/Finch.xml"
        echo "Installed Custom FileType XML: $profile/filetypes/Finch.xml"
    done
    echo "Done. Restart your JetBrains IDE to apply Custom FileType highlighting."
    exit 0
fi

# Default mode: install finch.tmbundle and register in options/textmate.xml
if [[ ! -d "$BUNDLE_SRC" ]]; then
    echo "Missing TextMate bundle source: $BUNDLE_SRC" >&2
    exit 1
fi

mkdir -p "$(dirname "$BUNDLE_DEST")"
TMP_BUNDLE="${BUNDLE_DEST}.tmp.$$"
rm -rf "$TMP_BUNDLE"
cp -R "$BUNDLE_SRC" "$TMP_BUNDLE"
rm -rf "$BUNDLE_DEST"
mv "$TMP_BUNDLE" "$BUNDLE_DEST"
echo "Installed TextMate bundle: $BUNDLE_DEST"

if [[ ${#PROFILES[@]} -eq 0 ]]; then
    echo "No RustRover*, IntelliJIdea*, or IdeaIC* profile directories found under:"
    echo "  $JB_CONFIG_ROOT"
    echo "The bundle is installed at $BUNDLE_DEST."
    echo "Re-run this script after launching your IDE, or add it via:"
    echo "  Settings > Editor > TextMate Bundles > +"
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

echo "Done. Restart your JetBrains IDE (or reload Settings > Editor > TextMate Bundles) to activate."
