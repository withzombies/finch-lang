//! Sibling modules may expose unrelated types with the same short name.

#![allow(clippy::expect_used)]

use std::fs;
use std::process::Command;
use std::time::Duration;

#[allow(clippy::panic)]
pub mod common;

#[test]
fn same_named_items_get_distinct_specializations() {
    let project = tempfile::tempdir().expect("create project");
    let write = |file: &str, body: &str| {
        let path = project.path().join(file);
        fs::create_dir_all(path.parent().expect("project directory")).expect("create module");
        fs::write(path, body).expect("write project file");
    };
    write(
        "finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    write(
        "src/model/types.finch",
        r#"
pub trait Rated {
    func rating() -> Int
    func taxed() -> Int { self.rating() * 2 }
}
pub struct Ticket<T> {
    pub let item: T
    let revision: Int = 3
    pub let bonus: Int = 5
    pub var first: T { self.item }
}
"#,
    );
    write(
        "src/model/actions.finch",
        r#"
impl<T: Rated> Rated for Ticket<T> {
    func rating() -> Int { self.first.taxed() + self.revision + self.bonus }
}
pub func total<T: Rated>(_ ticket: T, times: Int = 2, rebate: Int = 7) -> Int {
    let value = { ticket.taxed() }
    return value() * times - rebate
}
"#,
    );
    // Give both types identical layouts but different method bodies. A linker
    // that silently reused one specialization would produce the wrong price.
    for (region, fee) in [("east", 11), ("west", 19)] {
        write(
            &format!("src/{region}/types.finch"),
            &format!(
                r#"
import app.model
pub struct Item {{ pub let price: Int }}
impl model.Rated for Item {{
    func rating() -> Int {{ self.price + {fee} }}
}}
"#,
            ),
        );
    }
    write(
        "src/main.finch",
        r#"
import app.east
import app.west
import app.model

func main() {
    var sum = 0
    for i in 0..<4096 {
        let first = model.Ticket(item: east.Item(price: i))
        let second = model.Ticket(item: west.Item(price: i))
        let a = model.total(first.copy(bonus: 11), rebate: 3)
        let b = model.total(second.copy(bonus: 19), rebate: 5)
        precondition(a == 8 * i + 141)
        precondition(b == 8 * i + 235)
        sum += a + b
    }
    print("ok ticket \(sum)")
}
"#,
    );

    for release in [false, true] {
        let output = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(["run", "--no-cache", "--runtime-lib"])
                .arg(common::runtime_lib())
                .args(release.then_some("--release"))
                .current_dir(project.path()),
            Duration::from_secs(120),
        );
        assert!(output.status.success(), "release={release}: {output:?}");
        assert_eq!(output.stdout, b"ok ticket 135725056\n");
    }
}
