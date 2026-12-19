#!/usr/bin/env python3
"""Exercise Finch in isolated JetBrains SDK environments, without installing a plugin."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from xml.etree import ElementTree

sys.dont_write_bytecode = True
from build import ROOT, compile_plugin, find_ide, plugin_files, product_info


def run_sdk(ide):
    repo = ROOT.parents[1]
    with tempfile.TemporaryDirectory(prefix="finch-jb-tests-") as tmp:
        home = Path(tmp)
        classes = home / "classes"
        compile_plugin(ide, classes, sorted((ROOT / "tests").glob("*.java")))
        data = plugin_files(classes)
        for desc in ("META-INF/plugin.xml", "META-INF/finch-lsp.xml"):
            for entry in ElementTree.fromstring(data[desc]).iter():
                for attr in ("implementation", "implementationClass", "factoryClass", "class"):
                    classname = entry.get(attr)
                    if classname:
                        name = classname.replace(".", "/") + ".class"
                        if name not in data:
                            raise AssertionError("Missing extension " + classname)
        files = subprocess.check_output(
            ["git", "ls-files", "-z", "*.finch"], cwd=repo,
        ).decode().split("\0")
        info = product_info(ide)
        print("Testing", info["name"], info["buildNumber"], flush=True)
        jbr = ide / "jbr"
        java = jbr / ("Contents/Home/bin/java" if (jbr / "Contents").is_dir() else "bin/java")
        subprocess.run([
            str(java), "-ea", "-Djava.awt.headless=true", f"-Didea.home.path={ide}",
            f"-Duser.home={home}", f"-Didea.config.path={home / 'config'}",
            f"-Didea.log.path={home / 'log'}", f"-Didea.system.path={home / 'system'}",
            "-cp", os.pathsep.join([str(ide / "lib/*"), str(classes)]),
            "org.finchlang.jetbrains.PluginTest", *filter(None, files),
        ], cwd=repo, check=True, timeout=120)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ide", help="IDE installation root, .app or lib/ directory")
    run_sdk(find_ide(parser.parse_args().ide))
