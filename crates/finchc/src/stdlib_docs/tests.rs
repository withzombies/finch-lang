#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::doctest::{DoctestMode, DoctestOptions, check_mdbook, extract_fences, run_doctests};
use finch_diagnostics::ColorMode;
use finch_sema::module_loader::STDLIB_MODULES;
use finch_sema::presentation::native_doc_key_for_def;
use finch_sema::{BuiltinProperty, Ty};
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

/// A constructor row whose type has moved must stop the build, as a missing
/// explanation does, instead of leaving the page without its initializer.
#[test]
fn an_initializer_row_without_its_type_is_an_error() {
    let mut modules = BTreeMap::from([("prelude".to_owned(), Module::default())]);
    assert_eq!(
        native::initializers(&native::docs().unwrap(), &mut modules).unwrap_err(),
        "missing type prelude.Array for its initializer"
    );
    let modules = collect::load(SupportedTarget::MacOsArm64).unwrap();
    for (module, owner, sig) in [
        ("prelude", "Set", "Set<Element>()"),
        ("prelude", "Array", "Array<Element>()"),
        ("tasks", "Pool", "tasks.Pool(limit: Int)"),
    ] {
        let found = modules[module].items[owner]
            .iter()
            .flat_map(|item| &item.members)
            .filter(|m| m.kind == Kind::Initializer && m.signature == sig)
            .count();
        assert_eq!(found, 1, "{module}.{owner}");
    }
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
fn public_resource_owners_have_a_managed_path_in_the_guide() {
    // Audit the same typed catalog as the book, including native handles.
    // A new cleanup operation needs either an owned block or an explanation
    // of which operation already manages its lifetime.
    let guide = include_str!("../../../../guide/src/stdlib/resource-lifetimes.md");
    let modules = collect::load(SupportedTarget::MacOsArm64).unwrap();
    let mut missing = Vec::new();
    for (module, api) in modules {
        for item in api.items.values().flatten() {
            let methods = item
                .members
                .iter()
                .filter(|m| matches!(m.kind, Kind::Method | Kind::Requirement))
                .map(|m| m.name.as_str())
                .collect::<BTreeSet<_>>();
            if !methods.iter().any(|name| {
                matches!(
                    *name,
                    "use"
                        | "close"
                        | "cleanup"
                        | "shutdown"
                        | "finish"
                        | "finalize"
                        | "discard"
                        | "abandon"
                        | "release"
                        | "checkin"
                )
            }) {
                continue;
            }
            let owner = format!("{module}.{}", item.name);
            if !guide.contains(&format!("`{owner}`"))
                && !guide.contains(&format!("`{}`", item.name))
            {
                missing.push(format!("document {owner} in resource-lifetimes.md"));
            }
            if item.kind == Kind::Trait || methods.contains("use") {
                continue;
            }
            // These calls produce data, stop work, or manage a loan internally.
            let managed_by = match item.name.as_str() {
                "Server" => "serve",
                "Semaphore" => "withPermit",
                "BytePool" => "withBuffer",
                "Channels" => "withMessages",
                "Pool" | "RedisPool" => "withConnection",
                "SqlitePool" | "SqlPool" | "Feeder" | "Hasher" | "TextDecoder" | "CsvParser"
                | "Sha256Writer" => continue,
                _ => "use",
            };
            if !methods.contains(managed_by) {
                missing.push(format!(
                    "give {owner} a .{managed_by} block or review its owner"
                ));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// A row for a declaration that was renamed or removed would otherwise stay.
#[test]
fn every_native_docs_row_names_something_the_compiler_supplies() {
    let ctx = audit::library();
    let mut named = BTreeSet::new();
    for (&id, def) in ctx.defs.iter().filter(|(_, def)| def.span.is_dummy()) {
        named.extend(native_doc_key_for_def(&ctx, id));
        for case in ctx.enums.get(&id).iter().flat_map(|e| &e.cases) {
            named.insert(format!("{}.case.{}", def.name, case.name));
        }
    }
    named.extend(BuiltinProperty::all_for(&Ty::Float64).filter_map(BuiltinProperty::doc_key));
    for (_, ty) in native::primitive_types() {
        named.extend(native::page_name(&ty).map(String::from));
    }
    for (_, owner, _) in native::INITIALIZERS {
        named.insert(native::initializer_key(owner));
    }
    let rows: BTreeSet<String> = native::docs()
        .unwrap()
        .into_keys()
        .map(String::from)
        .collect();
    let stale: Vec<_> = rows.difference(&named).collect();
    assert!(
        stale.is_empty(),
        "remove from stdlib/native-docs.tsv, or rename to what it explains: {stale:#?}"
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
        let mut origins = Origins::new();
        let (before, after) = template.split_once(&marker).unwrap();
        let mut rendered = before.to_owned();
        render::module(&mut rendered, name, module, &mut origins);
        rendered.push_str(after);
        let blocks = extract_fences(&path, &rendered, &origins);
        assert!(!blocks.is_empty(), "{name} needs a working example");
        assert!(blocks.iter().all(|b| b.mode == DoctestMode::Check));
        for (source, example) in &module.examples {
            assert!(seen_files.insert(source.clone()));
            assert!(
                blocks.iter().any(|b| b.file == Path::new(source)
                    && b.start_line == example.line
                    && b.raw_source == example.code.strip_suffix('\n').unwrap()),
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
    assert_eq!(strings["parseInt"].len(), 1);
    assert!(strings.contains_key("Int.parse") && !strings.contains_key("parse"));
    assert_eq!(
        strings["parseInt"][0].signature,
        "pub func parseInt(utf8 bytes: [UInt8], in range: Range<Int>) -> Int?"
    );
    assert!(
        strings["TextDecoder"][0]
            .members
            .iter()
            .all(|field| field.name != "mode")
    );
    let prelude = &modules["prelude"].items;
    assert!(!prelude.contains_key("Channel"));
    for name in ["Display", "Debug"] {
        let text = |links: &std::collections::BTreeSet<super::Link>, name: &str| {
            links.iter().any(|l| l.text == name)
        };
        assert!(text(&prelude[name][0].implementors, "IOError"));
        assert!(text(&prelude["IOError"][0].traits, name));
    }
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
        "path": "api/collections.md",
        "content": "<!-- finch-api:collections -->\n\n```finch\nunknownOne()\n```",
        "sub_items": [{"Chapter": {"path": "nested.md",
            "content": "```finch\nunknownTwo()\n```", "sub_items": []}}]
    }}]}]);
    let (report, json) = check_mdbook(
        &input.to_string(),
        &DoctestOptions::default(),
        ColorMode::Plain,
    )
    .unwrap();
    let book: serde_json::Value = serde_json::from_str(&json).unwrap();
    let markdown = book["items"][0]["Chapter"]["content"].as_str().unwrap();
    assert!(markdown.contains("id=\"api-collections-chunked\""));
    assert!(markdown.contains("id=\"api-collections-binarySearch-2\""));
    assert!(markdown.contains("pub func chunked&lt;T&gt;(_ items: [T], size: Int) -&gt; [[T]]"));
    assert!(!markdown.contains("rt_text_parse_float64") && !markdown.contains(MARKER));
    assert_eq!(report.files_scanned, 2);
    assert!(report.passed >= 3);
    assert_eq!(report.ignored, 0);
    assert_eq!(report.failed, 2);
    assert_eq!(report.failures[0].file, Path::new("api/collections.md"));
    assert_eq!(report.failures[0].start_line, 3);
    assert!(
        report.failures[0]
            .reason
            .contains("api/collections.md:3 (doctest #")
    );
    assert_eq!(report.failures[1].file, Path::new("nested.md"));
    assert_eq!(report.failures[1].start_line, 1);
}

#[test]
fn identical_examples_keep_their_own_fences_in_rendered_order() {
    let mut module = Module::default();
    let code = "// ```finch\n//\n// # let n = 1\n// print(n)\n// ```";
    for (file, header) in [
        ("stdlib/demo/b.finch", "// Second file\n//\n"),
        ("stdlib/demo/a.finch", "// First file\n"),
    ] {
        module.examples.insert(
            file.into(),
            source::example(file, &format!("{header}{code}")).unwrap(),
        );
    }
    let mut reference = Reference {
        modules: Some(BTreeMap::from([("demo".to_owned(), module)])),
    };
    let path = Path::new("api/mixed.md");
    let mut markdown = "# 🐦
```finch
before()
```
<!-- finch-api:demo -->
~~~finch,no_run
between()
~~~
````markdown
<!-- finch-api:demo -->
````
<!-- finch-api:demo -->
```finch
after()
```"
    .replace('\n', "\r\n");
    let origins = reference
        .expand(path, &mut markdown, SupportedTarget::MacOsArm64)
        .unwrap();
    let blocks = extract_fences(path, &markdown, &origins);
    // The middle expansion is an illustration inside a larger fence.
    // Only the two expansions outside it contribute runnable examples.
    let labels: Vec<_> = blocks.iter().map(|b| b.display_label()).collect();
    assert_eq!(
        labels,
        [
            "api/mixed.md:2 (doctest #1)",
            "stdlib/demo/a.finch:2 (doctest #2)",
            "stdlib/demo/b.finch:3 (doctest #3)",
            "api/mixed.md:6 (doctest #4)",
            "stdlib/demo/a.finch:2 (doctest #5)",
            "stdlib/demo/b.finch:3 (doctest #6)",
            "api/mixed.md:13 (doctest #7)",
        ]
    );
    assert_eq!(blocks[3].mode, DoctestMode::NoRun);
    for index in [1, 2, 4, 5] {
        assert_eq!(blocks[index].raw_source, "\n# let n = 1\nprint(n)");
    }
}

#[test]
fn generated_examples_can_be_filtered_by_chapter_or_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("byte-order.md");
    fs::write(
        &file,
        "# Demo\n<!-- finch-api:endian -->\n\n```finch\nunknownAfterExpansion()\n```\n",
    )
    .unwrap();
    let run = |filter: &str| {
        run_doctests(
            &DoctestOptions {
                path: Some(file.clone()),
                filter: Some(filter.into()),
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .unwrap()
    };
    let chapter = run("byte-order.md");
    assert!(chapter.passed > 0);
    assert_eq!((chapter.failed, chapter.ignored), (1, 0));
    assert_eq!(chapter.failures[0].file, file);
    assert_eq!(chapter.failures[0].start_line, 4);
    assert_eq!(chapter.failures[0].index, chapter.passed + 1);
    let source = run("stdlib/endian/endian.finch");
    assert_eq!(
        (source.passed, source.failed, source.ignored),
        (1, 0, chapter.passed)
    );
}
