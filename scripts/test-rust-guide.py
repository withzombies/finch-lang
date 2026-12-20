#!/usr/bin/env python3
"""Build the guide's multi-file Rust examples, which need more than a Finch doctest."""

import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def blocks(chapter, language):
    path = ROOT / "guide/src" / f"rust-{chapter}.md"
    pattern = rf"^```{re.escape(language)}\n(.*?)^```[ \t]*$"
    return re.findall(pattern, path.read_text(encoding="utf-8"), re.MULTILINE | re.DOTALL)


def run(directory, *args, output=None, reject=None, **env):
    print(f"[{directory.name}] {' '.join(args)}", flush=True)
    result = subprocess.run(
        args, cwd=directory, text=True, encoding="utf-8", capture_output=True,
        env={**os.environ, "CARGO_NET_OFFLINE": "true", **env}, timeout=300,
    )
    if reject is not None:
        if result.returncode > 0 and reject in result.stderr:
            return
        expected = f"an error containing {reject!r}"
    elif result.returncode == 0 and (output is None or result.stdout.strip() == output):
        return
    else:
        expected = "success" if output is None else f"output {output!r}"
    raise SystemExit(f"Expected {expected}, got exit {result.returncode}\n"
                     f"{result.stdout}{result.stderr}")


def project(root, name, binding, main):
    path = root / name
    run(root, "finch", "new", name)
    manifest = path / "finch.toml"
    package = manifest.read_text(encoding="utf-8")
    if "[dependencies]" in binding:
        package = package.split("[dependencies]")[0]
    if binding.startswith("[package]"):
        package = ""
    manifest.write_text(package + "\n" + binding, encoding="utf-8")
    (path / "src/main.finch").write_text(main, encoding="utf-8")
    return path


def adapter(path, name, source, dependencies=""):
    # Give every library its own Cargo workspace, even with TMPDIR inside the repo.
    lib = path / name
    (lib / "src").mkdir(parents=True)
    (lib / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
        f"[workspace]\n[dependencies]\n{dependencies}", encoding="utf-8",
    )
    (lib / "src/lib.rs").write_text(source, encoding="utf-8")


def exercise(path, output="", **env):
    run(path, "finch", "lint", "--extended", "--deny-warnings")
    run(path, "finch", "run", output=output, **env)


def direct_and_wrapped(root):
    colors, stats = blocks("interop", "toml")
    direct, accumulator = blocks("interop", "finch,ignore")
    palette = project(root, "palette", colors, direct)
    run(palette, "finch", "tree")
    exercise(palette, "65535", COLORTERM="truecolor")

    library, caller, console = blocks("libraries", "finch,ignore")
    (palette / "src/lib.finch").write_text(library, encoding="utf-8")
    (palette / "src/main.finch").write_text(caller, encoding="utf-8")
    run(palette, "finch", "test")
    exercise(palette, "basic", COLORTERM="basic")
    run(palette, "finch", "run", output="RGB", COLORTERM="truecolor")

    (rust,) = blocks("interop", "rust")
    demo = project(root, "rust_interop_demo", stats, accumulator)
    adapter(demo, "rust_stats", rust)
    exercise(demo, "42")

    # Check the terminal caller against the real library without starting the UI.
    _, dependency = blocks("libraries", "toml")
    app = project(root, "viewer", dependency, console + "\nfunc main() {}\n")
    for subdir in ("console", "terminal"):
        shutil.copytree(ROOT / "examples/finch_agent" / subdir, app / subdir,
                        ignore=shutil.ignore_patterns("target", ".finch-cache"))
    run(app, "finch", "check")
    (app / "src/main.finch").write_text("import native\nfunc main() {}\n", encoding="utf-8")
    run(app, "finch", "check", reject="E0203")


def values(root):
    wire, exports = blocks("values", "toml")
    word, label = blocks("values", "finch,ignore")
    first_word, handle = blocks("values", "rust")
    labels = project(root, "labels", wire, word)
    adapter(labels, "wire", first_word)
    exercise(labels)

    (labels / "wire/src/lib.rs").write_text(first_word + "\n" + handle, encoding="utf-8")
    manifest = labels / "finch.toml"
    before = manifest.read_text(encoding="utf-8").split("exports =")[0]
    manifest.write_text(before + exports, encoding="utf-8")
    (labels / "src/main.finch").write_text(label, encoding="utf-8")
    exercise(labels)
    after_move = label.rstrip()[:-1] + "    print(alias.value())\n}\n"
    (labels / "src/main.finch").write_text(after_move, encoding="utf-8")
    run(labels, "finch", "check", reject="E0410")


def callbacks(root):
    names, callback, chunks = blocks("closures", "toml")
    first, ticket, observe, share = blocks("closures", "finch,ignore")
    draw, visit, reader, worker, start = blocks("closures", "rust")
    # The excerpts are parts of larger, tested functions and impl blocks.
    examples = ROOT / "stress/rust_callbacks"
    for excerpt, crate in [
        (draw, ROOT / "examples/finch_agent/terminal"),
        (worker, examples / "tickets/callbacks"),
        (start, examples / "feeds/callbacks"),
    ]:
        source = (crate / "src/lib.rs").read_text(encoding="utf-8")
        if " ".join(excerpt.split()) not in " ".join(source.split()):
            raise SystemExit(f"Rust callback excerpt differs from {crate}/src/lib.rs")

    birds = project(root, "birds", names, first)
    adapter(birds, "names", visit + "\n" + reader)
    exercise(birds, "2")
    manifest = birds / "finch.toml"
    before = manifest.read_text(encoding="utf-8").split("exports =")[0]
    manifest.write_text(before + 'exports = ["visit"]\n', encoding="utf-8")
    run(birds, "finch", "check", reject="E0908")

    tickets = project(root, "tickets", callback, ticket)
    (tickets / "callbacks").symlink_to(examples / "tickets/callbacks")
    exercise(tickets)
    shared = ticket.replace("answer(move ticket)", "answer(ticket)")
    (tickets / "src/main.finch").write_text(shared, encoding="utf-8")
    run(tickets, "finch", "check", reject="E0421")

    feeds = project(root, "feeds", chunks, observe)
    (feeds / "callbacks").symlink_to(examples / "feeds/callbacks")
    exercise(feeds, "2")
    (feeds / "src/main.finch").write_text(share, encoding="utf-8")
    exercise(feeds)


def futures(root):
    binding, _ = blocks("futures", "toml")
    (caller,) = blocks("futures", "finch,ignore")
    (rust,) = blocks("futures", "rust")
    replies = project(root, "replies", binding, caller)
    adapter(replies, "callbacks", rust)
    exercise(replies)
    with (replies / "finch.toml").open("a", encoding="utf-8") as manifest:
        manifest.write('blocking = ["reply"]\n')
    run(replies, "finch", "check", reject="E0912")

    sdk, binding = blocks("runtime", "toml")
    (caller,) = blocks("runtime", "finch,ignore")
    batch = project(root, "batch", binding, caller)
    adapter(batch, "adapter", "\n".join(blocks("runtime", "rust")), sdk)
    run(batch, "cargo", "check", "--manifest-path", "adapter/Cargo.toml")
    exercise(batch, "All checks passed")


def foreign_calls(root):
    (binding,) = blocks("ffi", "toml")
    (caller,) = blocks("ffi", "finch,ignore")
    (rust,) = blocks("ffi", "rust")
    _, expected = blocks("ffi", "text")
    names = project(root, "names", binding, caller)
    adapter(names, "c_text", rust)
    run(names, "cargo", "test", "--manifest-path", "c_text/Cargo.toml")
    run(names, "finch", "test")
    exercise(names, expected.strip())
    manifest = names / "finch.toml"
    data = manifest.read_text(encoding="utf-8")
    manifest.write_text(data.replace('"byte_count"', '"strlen"'), encoding="utf-8")
    run(names, "finch", "check", reject="E0906")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="finch-rust-guide-") as tmp:
        base = Path(tmp)
        (base / "finch-lang").symlink_to(ROOT)
        direct_and_wrapped(base)
        values(base)
        callbacks(base)
        futures(base)
        foreign_calls(base)
    print("Rust interop guide passed")
