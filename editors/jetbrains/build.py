#!/usr/bin/env python3
"""Build Finch's JetBrains plugin from an installed IDE, without Gradle or downloads."""

import argparse
import glob
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parent
PLUGIN = ROOT / "plugin"
OUT = ROOT.parents[1] / "target" / "jetbrains" / "finch-jetbrains.zip"


def candidates(override):
    if override:
        path = Path(override).expanduser().resolve()
        if path.suffix == ".app":
            path = path / "Contents"
        yield path.parent if path.name == "lib" else path
        return
    for pattern in (
        "/Applications/RustRover*.app/Contents",
        "~/Applications/RustRover*.app/Contents",
        "/Applications/IntelliJ IDEA*.app/Contents",
        "~/Applications/IntelliJ IDEA*.app/Contents",
        "~/Applications/JetBrains Toolbox/*.app/Contents",
        "~/Library/Application Support/JetBrains/Toolbox/apps/*/*/*.app/Contents",
        "~/.local/share/JetBrains/Toolbox/apps/*",
        "~/.local/share/JetBrains/Toolbox/apps/*/*",
        "~/.local/share/JetBrains/Toolbox/apps/*/ch-*/*",
        "/opt/RustRover*", "/opt/rustrover*", "/opt/idea*", "/usr/share/idea*",
        "/snap/rustrover/current", "/snap/intellij-idea*/current",
    ):
        for path in sorted(glob.glob(os.path.expanduser(pattern)), reverse=True):
            yield Path(path).resolve()


def product_info(ide):
    for file in (ide / "Resources/product-info.json", ide / "product-info.json"):
        if file.is_file():
            return json.loads(file.read_text(encoding="utf-8"))
    return {}


def find_ide(override=None):
    for root in candidates(override or os.getenv("FINCH_JETBRAINS_IDE_LIB")):
        info = product_info(root)
        if info.get("productCode") not in ("IU", "IC", "RR"):
            continue
        if int(info["buildNumber"].split(".")[0]) < 263:
            continue
        if (root / "lib/intellij.platform.dap.jar").is_file():
            return root
    raise SystemExit("Need an installed RustRover or IntelliJ IDEA 2026.3+ with Platform DAP. "
                     "Set FINCH_JETBRAINS_IDE_LIB to the IDE lib/ directory.")


def find_javac(ide):
    for path in (ide / "jbr/Contents/Home/bin/javac", ide / "jbr/bin/javac"):
        if path.is_file():
            return str(path)
    if os.getenv("JAVA_HOME"):
        path = Path(os.environ["JAVA_HOME"]) / "bin/javac"
        if path.is_file():
            return str(path)
    return shutil.which("javac") or "javac"


def compile_plugin(ide, dest, extra_sources=()):
    sources = sorted((PLUGIN / "src").rglob("*.java"))
    subprocess.run([
        find_javac(ide), "--release", "21", "-proc:none", "-encoding", "UTF-8",
        "-Xlint:all", "-Werror", "-cp", str(ide / "lib/*"), "-d", str(dest),
        *map(str, sources), *map(str, extra_sources),
    ], check=True)


def archive(entries):
    """Stable order and timestamps make two builds directly comparable."""
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w") as jar:
        for name, data in sorted(entries.items()):
            item = zipfile.ZipInfo(name, date_time=(2026, 1, 1, 0, 0, 0))
            item.external_attr = 0o644 << 16
            jar.writestr(item, data, compress_type=zipfile.ZIP_DEFLATED)
    return output.getvalue()


def plugin_files(classes):
    entries = {"META-INF/MANIFEST.MF": b"Manifest-Version: 1.0\r\n\r\n"}
    for root in (PLUGIN / "resources", classes):
        for file in root.rglob("*"):
            if file.is_file() and not file.name.startswith("."):
                entries[file.relative_to(root).as_posix()] = file.read_bytes()
    return entries


def build(ide, output):
    if output.suffix not in (".jar", ".zip"):
        raise SystemExit("Choose a .zip or .jar output path")
    info = product_info(ide)
    print(f"Compiling Finch against {info['name']} {info['buildNumber']}", flush=True)
    with tempfile.TemporaryDirectory(prefix="finch-jetbrains-") as temporary:
        classes = Path(temporary)
        compile_plugin(ide, classes)
        jar = archive(plugin_files(classes))
    data = archive({"finch-jetbrains/lib/finch-jetbrains.jar": jar}) if output.suffix == ".zip" else jar
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=output.parent, delete=False) as file:
        file.write(data)
    Path(file.name).replace(output)
    print(f"Built {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ide", help="IDE installation root, .app or lib/ directory")
    parser.add_argument("--output", type=Path, default=OUT, help="Destination .zip or .jar")
    args = parser.parse_args()
    build(find_ide(args.ide), args.output)
