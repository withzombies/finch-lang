"""Check `L0033` against the copies that a program makes.

Each function of `later_reads.finch` runs alone under `testing.expectInPlace`.
It has to copy exactly if one of its lines ends with `// copies`. The test
`later_reads` of `finch-lint` checks that the same lines are reported.

    python3 -I stress/updates-in-place/lint.py target/release/finchc target/release/libfinch_rt.a
"""

import pathlib
import re
import subprocess
import sys
import tempfile

FUNCTION = re.compile(r"^( *)func (\w+)\((_ \w+: \w+)\) -> \w+ \{\n(.*?)^\1\}", re.M | re.S)


def main() -> int:
    finchc, runtime = (str(pathlib.Path(arg).resolve()) for arg in sys.argv[1:3])
    source = pathlib.Path(__file__).with_name("later_reads.finch").read_text()
    wrong = 0
    with tempfile.TemporaryDirectory() as folder:
        for indent, name, parameter, body in FUNCTION.findall(source):
            if name == "adding":
                continue
            make = 'Bag(items: [1, 2, 3], names: ["a": 1], seen: Set<Int>().inserting(1).inserting(2), part: Part(list: [1, 2]))'
            call = f"b = b.{name}(7)\n        print(b.tag)" if indent else f"print({name}(b))"
            main_function = (
                f"import testing\n{source}\nfunc main() {{\n    testing.expectInPlace {{\n"
                f"        var b = {make}\n        {call}\n    }}\n}}\n"
            )
            for profile in ([], ["--release"]):
                path = pathlib.Path(folder, "one.finch")
                path.write_text(main_function)
                program = str(path.with_suffix(""))
                build = subprocess.run(
                    [finchc, "build", str(path), "-o", program, "--runtime-lib", runtime, *profile],
                    capture_output=True, text=True, stdin=subprocess.DEVNULL,
                )
                if build.returncode:
                    raise SystemExit(f"{name}: {build.stderr}")
                run = subprocess.run([program], capture_output=True, text=True)
                copies = "copied, because" in run.stderr
                if run.returncode and not copies:
                    raise SystemExit(f"{name}: {run.stderr}")
                if copies != ("// copies" in body):
                    wrong += 1
                    print(f"{name} {profile}: copies={copies} {run.stderr.strip()}")
    print(f"{len(FUNCTION.findall(source)) - 1} functions, {wrong} wrong")
    return wrong != 0


if __name__ == "__main__":
    sys.exit(main())
