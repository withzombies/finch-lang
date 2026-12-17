#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BUNDLE_SRC="$SCRIPT_DIR/finch.tmbundle"
FILETYPE_SRC="$SCRIPT_DIR/filetypes/Finch.xml"
PLUGIN_SRC="$SCRIPT_DIR/plugin"

MODE="textmate"
INSTALL_PLUGIN=1
INSTALL_LSP=1

usage() {
    cat <<'EOF'
Install Finch syntax highlighting, official Finch bird file icons, and LSP
integration for JetBrains IDEs (RustRover, IntelliJ IDEA).

Usage:
  ./editors/jetbrains/install.sh [--filetype-xml] [--no-plugin] [--no-lsp] [--help]

Options:
  (default)        Install finch.tmbundle (including Icons/), register it in
                   options/textmate.xml, build + install the companion Finch
                   plugin (icons + Platform LSP client) into every detected
                   RustRover*, IntelliJIdea*, and IdeaIC* profile, and build +
                   install finch-lsp when crates/finch-lsp/Cargo.toml is present.
  --filetype-xml   Install filetypes/Finch.xml instead of the TextMate bundle
                   (fallback for IDEs where the TextMate Bundles plugin is
                   disabled). Still installs the companion plugin and finch-lsp
                   unless disabled with --no-plugin / --no-lsp.
  --no-plugin      Skip building and installing the companion JetBrains plugin
                   (finch-jetbrains.jar).
  --no-lsp         Skip building and installing the finch-lsp binary even if
                   crates/finch-lsp/Cargo.toml is present.
  -h, --help       Show this help message.

Environment:
  FINCH_JETBRAINS_IDE_LIB
                   Optional path to a JetBrains IDE lib/ directory containing
                   platform JARs (overrides automatic IDE discovery when
                   compiling the companion plugin).
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --filetype-xml)
            MODE="filetype-xml"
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
    if [[ "$INSTALL_PLUGIN" -ne 1 ]]; then
        return 0
    fi
    if [[ ! -d "$PLUGIN_SRC/src" || ! -d "$PLUGIN_SRC/resources" ]]; then
        echo "Note: Companion plugin sources not found under $PLUGIN_SRC; skipping plugin." >&2
        return 0
    fi
    if [[ ${#PROFILES[@]} -eq 0 ]]; then
        return 0
    fi

    # Locate a local JetBrains IDE installation (preferring one that ships both
    # platform icon APIs and com.intellij.platform.lsp.api.*) and a compatible
    # javac (preferring the IDE's bundled JBR javac so bytecode versions always
    # match the IDE's platform JARs).
    local ide_info
    ide_info="$(
        python3 - "$OS_NAME" "${FINCH_JETBRAINS_IDE_LIB:-}" <<'PY'
import glob, os, shutil, sys, zipfile

os_name = sys.argv[1]
override_lib = sys.argv[2]

CORE_CLASSES = {
    "com/intellij/ide/FileIconProvider.class",
    "com/intellij/openapi/project/DumbAware.class",
    "com/intellij/openapi/util/IconLoader.class",
    "com/intellij/openapi/vfs/VirtualFile.class",
    "com/intellij/openapi/project/Project.class",
}
LSP_CLASSES = {
    "com/intellij/platform/lsp/api/LspServerSupportProvider.class",
    "com/intellij/platform/lsp/api/ProjectWideLspServerDescriptor.class",
    "com/intellij/platform/lsp/api/LspServerDescriptor.class",
    "com/intellij/platform/lsp/api/lsWidget/LspServerWidgetItem.class",
    "com/intellij/execution/configurations/GeneralCommandLine.class",
}

def inspect_lib_dir(lib_dir: str):
    if not os.path.isdir(lib_dir):
        return False, False
    needed_core = set(CORE_CLASSES)
    needed_lsp = set(LSP_CLASSES)
    for name in sorted(os.listdir(lib_dir)):
        if not name.endswith(".jar"):
            continue
        jar_path = os.path.join(lib_dir, name)
        try:
            with zipfile.ZipFile(jar_path) as zf:
                names = set(zf.namelist())
                needed_core -= names
                needed_lsp -= names
                if not needed_core and not needed_lsp:
                    return True, True
        except Exception:
            continue
    return (not needed_core), (not needed_lsp)

def find_jbr_javac(ide_root: str) -> str:
    for c in (
        os.path.join(ide_root, "jbr", "Contents", "Home", "bin", "javac"),
        os.path.join(ide_root, "jbr", "bin", "javac"),
    ):
        if os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    return ""

def find_system_javac() -> str:
    java_home = os.environ.get("JAVA_HOME", "")
    if java_home:
        c = os.path.join(java_home, "bin", "javac")
        if os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    return shutil.which("javac") or ""

candidates = []
if override_lib:
    abs_lib = os.path.abspath(override_lib)
    candidates.append((os.path.dirname(abs_lib), abs_lib))

home = os.path.expanduser("~")
if os_name == "Darwin":
    patterns = [
        "/Applications/RustRover*.app/Contents",
        f"{home}/Applications/RustRover*.app/Contents",
        "/Applications/IntelliJ IDEA*.app/Contents",
        f"{home}/Applications/IntelliJ IDEA*.app/Contents",
        f"{home}/Applications/JetBrains Toolbox/*.app/Contents",
        f"{home}/Library/Application Support/JetBrains/Toolbox/apps/*/*/*.app/Contents",
    ]
else:
    patterns = [
        f"{home}/.local/share/JetBrains/Toolbox/apps/*/ch-*/*",
        f"{home}/.local/share/JetBrains/Toolbox/apps/*/*",
        "/opt/RustRover*",
        "/opt/rustrover*",
        "/opt/idea*",
        "/usr/share/idea*",
        "/snap/rustrover/current",
        "/snap/intellij-idea*/current",
    ]

for pat in patterns:
    for ide_root in sorted(glob.glob(pat)):
        candidates.append((ide_root, os.path.join(ide_root, "lib")))

best = None  # (has_lsp, lib_dir, javac_bin)
for ide_root, lib_dir in candidates:
    has_core, has_lsp = inspect_lib_dir(lib_dir)
    if not has_core:
        continue
    javac_bin = find_jbr_javac(ide_root) or find_system_javac()
    if has_lsp and javac_bin:
        best = (True, lib_dir, javac_bin)
        break
    if best is None or (has_lsp and not best[0]) or (javac_bin and not best[2]):
        best = (has_lsp, lib_dir, javac_bin)

if best is None:
    print("\t\t0")
else:
    has_lsp, lib_dir, javac_bin = best
    print(f"{lib_dir}\t{javac_bin}\t{1 if has_lsp else 0}")
PY
    )"

    local ide_lib javac_bin has_lsp
    IFS=$'\t' read -r ide_lib javac_bin has_lsp <<< "$ide_info"

    if [[ -z "$ide_lib" ]]; then
        echo "Note: No local JetBrains IDE installation (lib/*.jar) detected; skipping companion Finch plugin."
        echo "      Set FINCH_JETBRAINS_IDE_LIB=/path/to/IDE/lib and re-run to build and install finch-jetbrains.jar."
        return 0
    fi
    if [[ -z "$javac_bin" || ! -x "$javac_bin" ]]; then
        echo "Note: No javac compiler found; skipping companion Finch plugin."
        echo "      Install JDK 17+ (or ensure the IDE's bundled JBR is present) and re-run."
        return 0
    fi

    TMP_BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/finch-jetbrains-plugin.XXXXXX")"
    local classes_dir="$TMP_BUILD_DIR/classes"
    local jar_out="$TMP_BUILD_DIR/finch-jetbrains.jar"
    mkdir -p "$classes_dir"

    local java_sources=()
    while IFS= read -r src; do
        [[ -z "$src" ]] && continue
        if [[ "$has_lsp" != "1" && "$(basename "$src")" == "FinchLspServerSupportProvider.java" ]]; then
            continue
        fi
        java_sources+=("$src")
    done < <(find "$PLUGIN_SRC/src" -type f -name '*.java' | sort)

    if [[ ${#java_sources[@]} -eq 0 ]]; then
        echo "Note: No Java sources found under $PLUGIN_SRC/src; skipping companion plugin." >&2
        return 0
    fi

    if ! "$javac_bin" --release 17 -encoding UTF-8 -Xlint:all,-deprecation -Werror \
        -cp "$ide_lib/*" -d "$classes_dir" "${java_sources[@]}"; then
        echo "Warning: Failed to compile companion Finch plugin with $javac_bin; skipping plugin install." >&2
        return 0
    fi

    # Build a deterministic, reproducible JAR (sorted entries, fixed ZIP timestamps)
    python3 - "$jar_out" "$PLUGIN_SRC/resources" "$classes_dir" "$has_lsp" <<'PY'
import os, sys, zipfile

jar_path, res_dir, classes_dir, has_lsp = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4] == "1"
FIXED_TIME = (2026, 1, 1, 0, 0, 0)

entries = {}
for base in (res_dir, classes_dir):
    for root, _, files in os.walk(base):
        for fname in files:
            full = os.path.join(root, fname)
            arc = os.path.relpath(full, base).replace(os.sep, "/")
            if not has_lsp and arc == "META-INF/finch-lsp.xml":
                continue
            with open(full, "rb") as f:
                data = f.read()
            if not has_lsp and arc == "META-INF/plugin.xml":
                text = data.decode("utf-8")
                text = text.replace(
                    '  <depends optional="true" config-file="finch-lsp.xml">com.intellij.modules.lsp</depends>\n',
                    "",
                )
                data = text.encode("utf-8")
            entries[arc] = data

manifest = (
    b"Manifest-Version: 1.0\r\n"
    b"Created-By: Finch JetBrains Installer\r\n"
    b"\r\n"
)

with zipfile.ZipFile(jar_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
    mi = zipfile.ZipInfo("META-INF/MANIFEST.MF", date_time=FIXED_TIME)
    mi.external_attr = 0o644 << 16
    zf.writestr(mi, manifest)
    for arc in sorted(entries):
        if arc == "META-INF/MANIFEST.MF":
            continue
        zi = zipfile.ZipInfo(arc, date_time=FIXED_TIME)
        zi.external_attr = 0o644 << 16
        zf.writestr(zi, entries[arc])
PY

    local plugin_features="icons"
    if [[ "$has_lsp" == "1" ]]; then
        plugin_features="icons + LSP client"
    fi

    for profile in "${PROFILES[@]}"; do
        local profile_name plugin_lib_dir target_jar tmp_jar
        profile_name="$(basename "$profile")"
        if [[ "$OS_NAME" == "Darwin" ]]; then
            plugin_lib_dir="$profile/plugins/finch-jetbrains/lib"
        else
            plugin_lib_dir="$JB_DATA_ROOT/$profile_name/plugins/finch-jetbrains/lib"
        fi
        mkdir -p "$plugin_lib_dir"
        target_jar="$plugin_lib_dir/finch-jetbrains.jar"
        tmp_jar="${target_jar}.tmp.$$"
        cp "$jar_out" "$tmp_jar"
        mv "$tmp_jar" "$target_jar"
        echo "Installed Finch plugin ($plugin_features): $target_jar"
    done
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
    install_jetbrains_plugin
    install_finch_lsp
    echo "Done. Restart your JetBrains IDE to apply Custom FileType highlighting, Finch icons, and LSP support."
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

install_jetbrains_plugin
install_finch_lsp

echo "Done. Restart your JetBrains IDE (or reload Settings > Editor > TextMate Bundles) to activate."
