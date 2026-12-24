//! The payload of a qualified case sets the type arguments of its enum.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

#[test]
fn a_match_or_a_closure_can_be_the_payload_of_a_generic_case() {
    let source = r#"enum Two<A> {
    case one(A)
    case run((Int) -> A)
    case none
}
class T { let n: Int }
func wrap<T>(_ v: T, _ k: Int) -> T? { Optional.some(match k { case 0 => v case _ => v }) }
func show(_ two: Two<String>) {
    match two {
        case .one(let text) => print(text)
        case .run(let make) => print(make(3))
        case .none => print("none")
    }
}
func main() {
    let k = 1
    show(Two.one(match k { case 0 => "a" case _ => "b" }))
    let one = Two.one(match k { case 0 => "a" case _ => "b" })
    show(one)
    let run = Two.run({ n in f"n{n}" })
    show(run)
    show(Two.none)
    let name = Optional.some(match k { case 0 => "a" case _ => "b" })
    print(name ?? "")
    let object = Optional.some(match k { case 0 => T(n: 0) case _ => T(n: 1) })
    print(object?.n ?? 9)
    let nested = Optional.some([match k { case 0 => 1 case _ => 2 }])
    print((nested ?? [])[0])
    print(wrap("w", 0) ?? "")
    let empty: Int? = Optional.none
    print(empty ?? 7)
}
"#;
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile("payloads", source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "b\nb\nn3\nnone\nb\n1\n2\nw\n7\n",
            "release={release}"
        );
    }
}
