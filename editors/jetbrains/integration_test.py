#!/usr/bin/env python3
"""Launch a real IDE headlessly with disposable settings, sources and a test-only starter."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
from build import ROOT, archive, compile_plugin, find_ide, plugin_files, product_info


def make_project(workspace):
    (workspace / "notes/src").mkdir(parents=True)
    (workspace / "finch.toml").write_text('[workspace]\nmembers = ["app", "notes"]\n')
    (workspace / "notes/finch.toml").write_text('[package]\nname = "notes"\nversion = "0.1.0"\n')
    (workspace / "notes/src/lib.finch").write_text('pub func song() -> String { "tweet" }\n')
    root = workspace / "app"
    (root / "src/bin").mkdir(parents=True)
    (root / "src/bin/tweet.finch").write_text('func main() { print("tweet") }\n')
    (root / "finch.toml").write_text('[package]\nname = "robin"\nversion = "0.1.0"\n')
    (root / "src/main.finch").write_text("""\
func main() {
    let count = score(19, 23)
    print(count)
}
""")
    (root / "src/counter.finch").write_text("""\
func score(_ a: Int, _ b: Int) -> Int {
    let sum = a + b
    let value = sum * 2
    return value
}

@Test
func testScoring() {
    #expect(score(1, 2) == 6)
}
""")


def make_plugin(ide, sandbox):
    classes = sandbox / "classes"
    compile_plugin(ide, classes, sorted((ROOT / "tests/integration").glob("*.java")))
    entries = plugin_files(classes)
    starter = b'<appStarter id="finchCheck" implementation="org.finchlang.jetbrains.FinchSmoke"/>'
    xml = "META-INF/plugin.xml"
    entries[xml] = entries[xml].replace(b"</extensions>", starter + b"</extensions>", 1)
    jar = sandbox / "plugins/finch-jetbrains/lib/finch-jetbrains.jar"
    jar.parent.mkdir(parents=True)
    jar.write_bytes(archive(entries))


def launch(ide, sandbox, finch, lsp):
    info = product_info(ide)
    boot = info["launch"][0]
    resources = ide / "Resources" if (ide / "Resources/product-info.json").exists() else ide
    java = (resources / boot["javaExecutablePath"]).resolve()
    vm = resources / boot["vmOptionsFilePath"]
    classpath = os.pathsep.join(str(ide / "lib" / item) for item in boot["bootClassPathJarNames"])
    options = [item for item in vm.read_text().splitlines()
               if item.startswith("-D") and not item.startswith("-Didea.paths.selector=")]
    options.extend(item.replace("$APP_PACKAGE", str(ide.parent)).replace("$IDE_HOME", str(ide))
                   for item in boot["additionalJvmArguments"] if not item.startswith("-Dsplash="))
    paths = [f"-Didea.{part}.path={sandbox / part}" for part in ("config", "system", "log", "plugins")]
    home = sandbox / "home"
    home.mkdir()
    env = dict(os.environ, HOME=str(home), FINCH_BIN=str(finch), FINCH_LSP_BIN=str(lsp))
    print(f"Launching {info['name']} {info['buildNumber']} with an isolated profile", flush=True)
    proc = subprocess.run([
        str(java), "-Xmx1536m", "-Xms192m", *options, *paths, "-Djava.awt.headless=true",
        f"-Didea.home.path={ide}", f"-Duser.home={home}", "-Didea.initially.ask.for.config=never",
        "-Didea.no.platform.update=true", "-Didea.auto.reload.plugins=false", "-Dide.no.platform.update=true",
        "-cp", classpath, boot["mainClass"], "finchCheck",
    ], env=env, cwd=sandbox, timeout=120, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, errors="replace")
    if proc.returncode or "Finch integration passed" not in proc.stdout:
        print(proc.stdout[-8000:], file=sys.stderr)
        log = sandbox / "log/idea.log"
        if log.exists():
            print(log.read_text(errors="replace")[-4000:], file=sys.stderr)
        raise SystemExit("Integration failed. The IDE must support headless startup with a fresh profile.")
    for line in proc.stdout.splitlines():
        if line.startswith("Finch "):
            print(line)


def executable(path, name):
    found = shutil.which(path or name)
    if not found:
        raise SystemExit(f"Cannot find {path or name}")
    return Path(found).resolve()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ide", required=True, help="Use an installed IntelliJ IDEA or RustRover SDK")
    parser.add_argument("--finch", default=os.getenv("FINCH_BIN"), help="Finch CLI with native debug info")
    parser.add_argument("--lsp", default=os.getenv("FINCH_LSP_BIN"), help="Path to finch-lsp")
    args = parser.parse_args()
    ide = find_ide(args.ide)
    finch = executable(args.finch, "finch")
    sibling = finch.with_name("finch-lsp")
    lsp = executable(args.lsp or (str(sibling) if sibling.is_file() else None), "finch-lsp")
    with tempfile.TemporaryDirectory(prefix="finch-jetbrains-") as temporary:
        sandbox = Path(temporary).resolve()
        make_project(sandbox / "Finch app")
        make_plugin(ide, sandbox)
        launch(ide, sandbox, finch, lsp)


if __name__ == "__main__":
    main()
