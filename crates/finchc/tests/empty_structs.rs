//! A struct without fields has no storage. A field, a tuple or another struct
//! can still hold one, and its methods can be called there.

use std::process::Command;
use std::time::Duration;

#[allow(clippy::expect_used, clippy::panic)]
pub mod common;

#[test]
fn methods_of_an_empty_struct_work_wherever_it_is_stored() {
    let source = r#"struct Mailer {}
impl Mailer { func greet(_ name: String) -> Int { name.count } }
struct Crew { let mailer: Mailer }
impl Crew { func go() -> Int { self.mailer.greet("a") } }
struct Fleet { let crew: Crew }
struct Mixed { let before: Int
 let mailer: Mailer
 let after: String }
class Office { let crew: Crew }
enum Desk { case empty(Crew)
 case used(Int, Mailer) }
func ask(_ desk: Desk) -> Int {
    match desk {
        case let .empty(crew) => crew.mailer.greet("four")
        case let .used(n, mailer) => n + mailer.greet("12")
    }
}
func main() {
    let crew = Crew(mailer: Mailer())
    print(crew.go())
    print(Fleet(crew: crew).crew.mailer.greet("ab"))
    let mixed = Mixed(before: 1, mailer: Mailer(), after: "end")
    print(f"{mixed.before} {mixed.mailer.greet("abc")} {mixed.after}")
    print(Office(crew: crew).crew.mailer.greet("abcd"))
    let pair = (Mailer(), Mailer())
    print(pair.1.greet("abcde"))
    let crews = [crew, crew]
    print(crews[1].mailer.greet("abcdef"))
    print(ask(.empty(crew)) + ask(.used(1, Mailer())))
    let later = { () -> Int in crew.mailer.greet("abcdefgh") }
    print(later())
}
"#;
    let expected = "1\n2\n1 3 end\n4\n5\n6\n7\n8\n";
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile("empty_structs", source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "release={release}"
        );
    }
}
