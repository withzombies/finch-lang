//! Compiled code reads elements itself. It has to find what the runtime
//! stored, for every kind of element and every array that the runtime makes.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"import process

struct Mixed: Equatable {
    let flag: UInt8
    let wide: Int
    let half: UInt16
}

struct Named {
    let name: String
    let id: Int
}

class Node { let id: Int }

enum Shape {
    case dot
    case line(Int)
    case label(String)
}

func size(_ shape: Shape) -> Int {
    match shape {
        case .dot => 0
        case .line(let n) => n
        case .label(let text) => text.utf8.count
    }
}

func keep(_ first: Mixed, _ count: Int) -> Int { first.wide + count }

func main() {
    let flags = [true, false, true]
    print(f"{flags[0]} {flags[1]} {flags[2]}")
    let small: [UInt8] = [1, 2, 255]
    print(f"{small[0]} {small[1]} {small[2]}")
    let floats = [0.5, 1.5]
    print(f"{floats[0]} {floats[1]}")
    var mixed = [Mixed(flag: 1, wide: -2, half: 3), Mixed(flag: 4, wide: 5, half: 65535)]
    print(f"{mixed[1].flag} {mixed[1].wide} {mixed[1].half} {mixed[0] == mixed[1]}")
    let pairs = [(1, true), (2, false)]
    let (number, truth) = pairs[1]
    print(f"{number} {truth}")
    let maybe: [Int?] = [nil, .some(7)]
    print(f"{maybe[0] ?? -1} {maybe[1] ?? -1}")

    // The first argument is read before the array gets a new value.
    print(keep(mixed[0], { mixed = [mixed[1]]
        return mixed.count }()))
    print(mixed[0].wide)

    let names = "red,green,blue".split(separator: ",")
    print(f"{names[0]} {names[2]}")
    let named = [Named(name: "a", id: 1), Named(name: "bc", id: 2)]
    print(f"{named[1].name} {named[1].id}")
    let nodes = [Node(id: 1), Node(id: 2)]
    print(nodes[1].id)
    let shapes: [Shape] = [.dot, .line(4), .label("three")]
    print(f"{size(shapes[0])} {size(shapes[1])} {size(shapes[2])}")
    let nested = [[1, 2], [], [3]]
    print(f"{nested[0][1]} {nested[1].count} {nested[2][0]}")
    let steps: [(Int) -> Int] = [{ n in n + 1 }, { n in n * number }]
    print(f"{steps[0](5)} {steps[1](5)}")

    var total = 0
    for byte in "h\u{e9}".utf8 { total = total + Int(byte) }
    for scalar in "h\u{e9}".scalars { total = total + 1 }
    let bytes = "h\u{e9}".utf8.toArray()
    print(f"{total} {bytes.count} {bytes[2]} {"xyz".utf8[1]}")
    print(f"{"h\u{e9}".utf16.toArray()[1]} {"h\u{e9}".utf32.toArray()[0]}")
    let table = [1: "one"]
    for (key, value) in table { print(f"{key} {value}") }
    for member in Set.from([9]) { print(member) }
    print(f"{small.get(3) ?? 0} {small.get(-1) ?? 0} {small.get(2) ?? 0}")

    let empty: [Int] = []
    match process.args().last ?? "" {
        case "high" => print(small[small.count])
        case "low" => print(small[small.count - 4])
        case "empty" => print(empty[0])
        case "text" => print("abc".utf8[small.count])
        case "before" => print("abc".utf8[small.count - 4])
        case _ => print("done")
    }
}
"#;

const OUTPUT: &str = "true false true
1 2 255
0.5 1.5
4 5 65535 false
2 false
-1 7
-1
5
red blue
bc 2
2
0 4 5
2 0 3
6 10
470 3 169 121
233 104
1 one
9
0 0 255
";

#[test]
fn every_kind_of_element_is_read_where_the_runtime_stored_it() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("array_reads", PROGRAM, release);
        let clif = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-clif")
                .arg(dir.path().join("array_reads.finch"))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(clif.status.success(), "{clif:?}");
        let run = |how: &str| {
            let out = common::run_bounded(Command::new(&exe).arg(how), Duration::from_secs(30));
            let text = |bytes| String::from_utf8(bytes).expect("UTF-8 output");
            (out.status.success(), text(out.stdout), text(out.stderr))
        };
        let (ok, text, _) = run("");
        assert!(ok);
        assert_eq!(text, format!("{OUTPUT}done\n"));
        let line = |how: &str| {
            let case = format!("case \"{how}\"");
            1 + PROGRAM
                .lines()
                .position(|l| l.contains(&case))
                .expect("case")
        };
        for (how, message) in [
            ("high", "array index 3 out of bounds for length 3"),
            (
                "low",
                "array index 18446744073709551615 out of bounds for length 3",
            ),
            ("empty", "array index 0 out of bounds for length 0"),
            ("text", "UTF-8 index 3 out of bounds for length 3"),
            ("before", "UTF-8 index -1 out of bounds for length 3"),
        ] {
            let (ok, text, error) = run(how);
            assert!(!ok && text == OUTPUT, "{how}: {text}");
            let place = format!("array_reads.finch:{}:", line(how));
            assert!(
                error.contains(message) && error.contains(&place),
                "{how}: {error}"
            );
        }
    }
}
