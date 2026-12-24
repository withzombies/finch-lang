//! A text literal lasts as long as the program. Reading one makes no string,
//! and no edit can reach it.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const SOURCE: &str = r#"func label() -> String { "label" }

func change(_ text: String) -> String {
    var out = text
    out = out + "!"
    return out
}

func build(_ n: Int) -> String {
    var out = ""
    for i in 0..<n {
        out = out + "ab"
        out = out + f"{i}"
    }
    return out
}

func which(_ name: String) -> Int {
    match name { case "" => 0
        case "one" => 1
        case "zw\u{F6}lf" => 12
        case _ => -1 }
}

func main() {
    for _ in 0..<3 {
        var text = "start"
        if text == "start" { text = text + "ed" }
        text = text + "." + label()
        print(f"{text} {label() == "label"} {change("label")} {change(label())}")
    }
    print(build(4))
    print(f"{which("")} {which("one")} {which("zw\u{F6}lf")} {which("on")}")
    let ages = ["ann": 1, "bob": 2]
    print(f"{ages["bob"] ?? 0} {ages["eve"] ?? 0} {ages.containsKey("ann")}")
    print("a,b,c".split(separator: ",").count)

    // Many tasks read the same literals.
    let hits = Atomic(0)
    withScope { scope in
        for task in 0..<8 {
            scope.spawn {
                let name = f"task {task % 2}"
                var found = 0
                for _ in 0..<500 {
                    if name == "task 1" { found = found + 1 }
                    let made = "" + "task 1"
                    if (made + "x").hasPrefix(name) { found = found + 1 }
                }
                _ = hits.add(found)
            }
        }
    }
    print(hits.read())
}
"#;

const OUTPUT: &str = "started.label true label! label!
started.label true label! label!
started.label true label! label!
ab0ab1ab2ab3
0 1 12 -1
2 0 true
3
4000
";

#[test]
fn reading_or_changing_a_text_leaves_its_literal_alone() {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile("literals", SOURCE, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(30));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).expect("UTF-8 output"), OUTPUT);
    }
}
