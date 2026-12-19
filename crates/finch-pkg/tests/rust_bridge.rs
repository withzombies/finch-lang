//! Compile a real Rust crate and call it from native Finch. A wrapper-only
//! test cannot see a disagreement in register order, tags, or ARC ownership.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::process::Command;
use tempfile::TempDir;

const LIBRARY: &str = r#"
use std::sync::atomic::{AtomicUsize, Ordering};

pub fn join_text(a: &str, b: String, tail: i64) -> String {
    format!("{a}|{b}|{tail}")
}

pub fn echo_bytes(bytes: &[u8], more: Vec<u8>) -> Vec<u8> {
    let mut result = Vec::with_capacity(40);
    result.extend_from_slice(bytes);
    result.extend(more);
    result
}

pub fn trim(input: &str) -> &str { input.trim() }
pub fn head(input: &[u8]) -> Option<&[u8]> { input.get(..2) }

pub fn echo_optional(input: Option<&str>) -> Option<String> {
    input.map(str::to_owned)
}

pub fn split_bytes(input: Option<Vec<u8>>) -> Result<Option<Vec<u8>>, String> {
    match input {
        None => Ok(None),
        Some(v) if v.is_empty() => Err("empty".into()),
        other => Ok(other),
    }
}

pub fn round_trip(x: Option<i64>, flag: bool) -> Result<i64, i64> {
    if flag { Ok(x.unwrap_or(-1)) } else { Err(x.unwrap_or(-2)) }
}

pub fn check_text(text: Option<String>) -> Result<(), String> {
    if text.as_deref() == Some("bird") { Ok(()) } else { Err("missing".into()) }
}

pub fn narrow(x: i16) -> i8 { if x == -1333 { -50 } else { 0 } }

pub fn scalars(a: i8, b: u16, c: f64, d: bool) -> bool {
    a == -9 && b == 65321 && c == 2.5 && d
}

static DROPS: AtomicUsize = AtomicUsize::new(0);

pub fn drops() -> usize { DROPS.load(Ordering::SeqCst) }

pub struct Label(String);

impl Drop for Label {
    fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); }
}

impl Label {
    pub fn new(text: &str) -> Self { Self(text.into()) }
    pub fn append(&mut self, suffix: &str) { self.0.push_str(suffix); }
    pub fn value(&self) -> &str { &self.0 }
    pub fn finish(self) -> String { self.0.clone() }
}

pub fn maybe_label(text: &str) -> Result<Label, String> {
    if text.is_empty() { Err("missing label".into()) } else { Ok(Label::new(text)) }
}
"#;

const CLIENT: &str = r#"
import wire

func testBuffers() {
    let text = "F🐦\u{0}é"
    precondition(wire.joinText(text, "", -17) == text + "||-17")
    let bytes: [UInt8] = [0, 255, 1]
    let empty: [UInt8] = []
    let joined = wire.echoBytes(bytes, [42])
    precondition(joined.count == 4)
    precondition(joined[1] == 255 && joined[3] == 42)
    precondition(wire.echoBytes(empty, empty).isEmpty)
    precondition(bytes.count == 3)
    precondition(wire.scalars(-9, 65321, 2.5, true))
    precondition(wire.narrow(-1333) == -50)
    precondition(wire.checkText(.some("bird")).isOk)
    precondition((wire.checkText(nil).err() ?? "") == "missing")
    precondition(wire.trim("  " + text + "  ") == text)
    guard let first = wire.head(bytes) else { precondition(false); return }
    precondition(first.count == 2 && first[1] == 255)
    precondition(wire.head(empty) == nil)
}

func testTags() {
    precondition(wire.echoOptional(nil) == nil)
    precondition((wire.echoOptional(.some("")) ?? "missing") == "")
    precondition((wire.echoOptional(.some("🐦")) ?? "") == "🐦")
    precondition(wire.roundTrip(.some(91), true).unwrapOr(0) == 91)
    precondition(wire.roundTrip(nil, false).err() == .some(-2))

    guard let nothing = wire.splitBytes(nil).ok() else { precondition(false); return }
    precondition(nothing == nil)
    precondition((wire.splitBytes(.some([])).err() ?? "") == "empty")
    guard let some = wire.splitBytes(.some([255, 0])).ok() else { precondition(false); return }
    guard let bytes = some else { precondition(false); return }
    precondition(bytes.count == 2 && bytes[0] == 255)
}

func sharedLabel() {
    let label = wire.Label.new("bird")
    let alias = label
    let original = label.value()
    alias.append("🐦")
    precondition(original == "bird")
    precondition(label.value() == "bird🐦")
}

func consumedLabel() {
    let label = wire.Label.new("finch")
    precondition(label.finish() == "finch")
}

func resultLabel() {
    precondition((wire.maybeLabel("").err() ?? "") == "missing label")
    guard let label = wire.maybeLabel("good").ok() else { precondition(false); return }
    precondition(label.value() == "good")
}

func main() {
    testBuffers()
    testTags()
    precondition(wire.drops() == 0)
    sharedLabel()
    precondition(wire.drops() == 1)
    consumedLabel()
    precondition(wire.drops() == 2)
    resultLabel()
    precondition(wire.drops() == 3)
    print("Rust bridge OK")
}
"#;

fn project() -> TempDir {
    let temp = TempDir::new().expect("temporary package");
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("wire/src")).unwrap();
    fs::write(
        root.join("wire/Cargo.toml"),
        r#"[package]
name = "wire"
version = "0.1.0"
edition = "2024"

[workspace]
"#,
    )
    .unwrap();
    fs::write(root.join("wire/src/lib.rs"), LIBRARY).unwrap();
    fs::write(
        root.join("finch.toml"),
        r#"[package]
name = "client"
version = "0.1.0"

[rust.wire]
path = "wire"
exports = [
    "join_text", "trim", "head", "echo_bytes", "echo_optional", "split_bytes", "round_trip",
    "scalars", "narrow", "check_text", "drops", "Label::new", "Label::append", "Label::value",
    "Label::finish", "maybe_label",
]
"#,
    )
    .unwrap();
    fs::write(root.join("src/main.finch"), CLIENT).unwrap();
    temp
}

#[test]
fn rust_and_finch_agree_on_buffers_tags_scalars_and_handle_lifetimes() {
    let package = project();
    for args in [&["run"][..], &["run", "--release"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_finch"))
            .current_dir(package.path())
            .args(args)
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}\n{}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("Rust bridge OK"));
    }
}
