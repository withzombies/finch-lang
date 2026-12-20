#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::doctest::{DoctestMode, check_mdbook_preprocessor_json, extract_markdown_doctests};
use finch_diagnostics::ColorMode;
use finch_sema::module_loader::STDLIB_MODULES;
use std::fs;

#[test]
fn only_complete_runnable_header_examples_pass() {
    for text in [
        "// no example",
        "// ```finch\n// ```",
        "// ```finch\n// let x = 1",
        "// ```finch,ignore\n// func broken()\n// ```",
        "pub let x = 1\n// ```finch\n// print(1)\n// ```",
    ] {
        assert!(source::example("sample.finch", text).is_err(), "{text}");
    }
    let sample = source::example(
        "demo.finch",
        "// Heading\n//\n// ```finch\n// func main() {\n//     print(1)\n// }\n// ```\n",
    )
    .unwrap();
    assert_eq!(sample.title, "Heading");
    assert_eq!(sample.line, 3);
    assert_eq!(sample.code, "func main() {\n    print(1)\n}\n");
}

#[test]
fn source_signatures_keep_strings_and_hide_bodies() {
    let mut map = finch_sema::SourceMap::new();
    let id = map.add_file(
        "example.finch",
        "pub func banner(\n  _ text: String = \"space { here\"\n) -> String { text }",
    );
    let file = map.get(id).unwrap();
    let sig = source::declaration(&map, file.full_span());
    assert_eq!(
        sig,
        "pub func banner( _ text: String = \"space { here\" ) -> String"
    );
}

#[test]
fn all_modules_have_linked_pages_examples_and_documentation() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let summary = fs::read_to_string(root.join("guide/src/SUMMARY.md")).unwrap();
    let index = fs::read_to_string(root.join("guide/src/api/index.md")).unwrap();
    assert!(summary.contains("(api/index.md)") && index.contains("<!-- finch-api:index -->"));
    let modules = collect::load(SupportedTarget::MacOsArm64).unwrap();
    assert_eq!(modules.len(), STDLIB_MODULES.len() + 1);
    let mut seen_files = BTreeSet::new();
    for (name, module) in &modules {
        assert!(
            summary.contains(&format!("(api/{name}.md)")),
            "missing {name} in summary"
        );
        assert!(
            index.contains(&format!("({name}.md)")),
            "missing {name} in API index"
        );
        let path = root.join(format!("guide/src/api/{name}.md"));
        let template = fs::read_to_string(&path).unwrap();
        let marker = format!("<!-- finch-api:{name} -->");
        assert_eq!(template.matches(&marker).count(), 1, "{name}");
        let mut rendered = String::new();
        render::module(&mut rendered, name, module);
        let blocks = extract_markdown_doctests(&path, &template.replace(&marker, &rendered));
        assert!(!blocks.is_empty(), "{name} needs a working example");
        assert!(blocks.iter().all(|b| b.mode == DoctestMode::Check));
        for (source, example) in &module.examples {
            assert!(seen_files.insert(source.clone()));
            assert!(
                blocks
                    .iter()
                    .any(|b| b.raw_source.trim() == example.code.trim()),
                "{source}"
            );
        }
        for item in module.items.values().flatten() {
            for decl in std::iter::once(item).chain(&item.members) {
                assert!(!decl.signature.is_empty(), "{name}.{}", decl.name);
                assert!(
                    !decl.doc.is_empty(),
                    "{name}.{}.{} needs documentation",
                    item.name,
                    decl.name
                );
                assert!(
                    !decl.signature.contains("static init("),
                    "{}",
                    decl.signature
                );
                if let Some(src) = &decl.source {
                    assert!(
                        src.path.starts_with("stdlib/") && !src.path.ends_with("_tests.finch"),
                        "{}",
                        src.path
                    );
                }
            }
        }
    }
    // A new file that never made it into the compiler manifest must not
    // silently disappear from both the library and the book.
    for dir in fs::read_dir(root.join("stdlib")).unwrap().flatten() {
        if !dir.path().is_dir() {
            continue;
        }
        for file in fs::read_dir(dir.path()).unwrap().flatten() {
            let path = file.path();
            let relative = path.strip_prefix(&root).unwrap().to_str().unwrap();
            if relative.ends_with(".finch") && !relative.ends_with("_tests.finch") {
                assert!(
                    seen_files.contains(relative),
                    "unregistered file {relative}"
                );
            }
        }
    }
    let strings = &modules["strings"].items;
    assert_eq!(
        strings["parseFloat64"][0].signature,
        "pub func parseFloat64(_ text: String) -> Float64?"
    );
    assert_eq!(strings["parseInt"].len(), 2);
    assert!(
        strings["TextDecoder"][0]
            .members
            .iter()
            .all(|field| field.name != "mode")
    );
    let prelude = &modules["prelude"].items;
    assert!(!prelude.contains_key("Channel"));
    assert!(
        prelude["UInt64"][0]
            .members
            .iter()
            .any(|m| m.name == "max" && m.doc.contains("0xFFFF_FFFF_FFFF_FFFF"))
    );
    assert!(
        modules["json"].items["encode"][0]
            .signature
            .contains("T: Encode")
    );
    let transport = &modules["http"].items["NativeHttpTransport"][0];
    assert!(
        transport
            .members
            .iter()
            .any(|m| m.kind == Kind::Implementation && m.name == "send")
    );
    assert!(
        modules["sql"].items["ToSqlValue"][0]
            .implementors
            .iter()
            .any(|l| l.text == "[UInt8]")
    );
}

#[test]
fn mdbook_checks_expanded_examples_and_preserves_diagnostic_order() {
    let input = serde_json::json!([{}, {"items": [{"Chapter": {
        "path": "api/strings.md",
        "content": "<!-- finch-api:strings -->\n\n```finch\nunknownOne()\n```",
        "sub_items": [{"Chapter": {"path": "nested.md",
            "content": "```finch\nunknownTwo()\n```", "sub_items": []}}]
    }}]}]);
    let (report, json) =
        check_mdbook_preprocessor_json(&input.to_string(), None, false, ColorMode::Plain).unwrap();
    let book: serde_json::Value = serde_json::from_str(&json).unwrap();
    let markdown = book["items"][0]["Chapter"]["content"].as_str().unwrap();
    assert!(markdown.contains("id=\"api-strings-parseFloat64\""));
    assert!(markdown.contains("id=\"api-strings-parseInt-2\""));
    assert!(markdown.contains("pub func parseFloat64(_ text: String) -&gt; Float64?"));
    assert!(!markdown.contains("rt_text_parse_float64") && !markdown.contains(MARKER));
    assert_eq!(report.files_scanned, 2);
    assert!(report.passed >= 3);
    assert_eq!(report.ignored, 0);
    assert_eq!(report.failed, 2);
    assert_eq!(report.failures[0].file, Path::new("api/strings.md"));
    assert_eq!(report.failures[1].file, Path::new("nested.md"));
}
