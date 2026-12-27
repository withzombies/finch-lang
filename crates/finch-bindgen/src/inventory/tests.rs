use finch_abi::SupportedTarget;

use super::explicit::ExplicitInventory;
use super::*;
use crate::error::BindgenError;
use crate::manifest::FinchManifest;

const SAMPLE_RUST_CRATE: &str = r#"
mod internal {
    pub struct HiddenHelper;

    pub struct Regex {
        pattern: String,
    }

    pub enum Error {
        Syntax(String),
    }

    impl Regex {
        pub fn new(pattern: &str) -> Result<Self, Error> {
            let _ = pattern;
            Err(Error::Syntax(String::new()))
        }

        pub fn is_match(&self, text: &str) -> bool {
            let _ = text;
            false
        }

        pub fn find_first(&self, text: &str) -> Option<String> {
            let _ = text;
            None
        }

        fn secret_helper(&self) -> i64 {
            1
        }
    }
}

pub use internal::{Regex, Error};

pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}

pub fn parse<T>(input: &str) -> Option<T> {
    let _ = input;
    None
}

fn private_add(a: i64, b: i64) -> i64 {
    a + b
}
"#;

#[test]
fn foreign_blocks_do_not_consume_the_following_items_modifiers() {
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let source = r#"
            unsafe extern "C" { fn strlen(s: *const i8) -> usize; }
            pub fn byte_count(s: &str) -> usize { s.len() }

            pub mod inner {
                unsafe extern "C" { fn close(fd: i32) -> i32; }
                pub async fn read() -> usize { 42 }
                unsafe extern "C" { fn getpid() -> i32; }
            }
            pub extern "C" fn answer() -> i32 { 42 }
        "#;
    let inv = parse_rust_source("adapter", source, &ctx).expect("parse adapter");
    for name in ["byte_count", "inner::read", "answer"] {
        let function = &inv.functions[name];
        assert!(function.is_pub, "{name} lost its visibility");
        assert!(!function.is_unsafe, "{name} inherited unsafe");
    }
    assert!(inv.functions["inner::read"].is_async);
    assert_eq!(inv.functions.len(), 3, "foreign declarations stay private");
}

#[test]
fn parses_reexports_methods_and_generics() {
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).expect("parse ok");

    assert!(inv.types.contains_key("Regex"));
    assert!(inv.types.contains_key("Error"));
    assert!(inv.functions.contains_key("Regex::new"));
    assert!(inv.functions.contains_key("Regex::is_match"));
    assert!(inv.functions.contains_key("Regex::find_first"));
    assert!(inv.functions.contains_key("first_word"));
    assert!(inv.functions.contains_key("parse"));
    assert!(inv.functions.contains_key("private_add"));
    assert!(!inv.functions["private_add"].is_pub);

    let re_new = &inv.functions["Regex::new"];
    assert!(re_new.is_pub);
    assert_eq!(re_new.receiver, ReceiverKind::None);
    assert_eq!(
        re_new.return_type,
        RustType::Result {
            ok: Box::new(RustType::Opaque("Regex".to_string())),
            err: Box::new(RustType::Opaque("Error".to_string())),
        }
    );

    let is_match = &inv.functions["Regex::is_match"];
    assert_eq!(is_match.receiver, ReceiverKind::SharedRef);
    assert_eq!(is_match.params.len(), 1);
    assert_eq!(is_match.params[0].ty, RustType::StrRef);
    assert_eq!(is_match.return_type, RustType::Bool);

    let parse_fn = &inv.functions["parse"];
    assert_eq!(parse_fn.generics, vec!["T".to_string()]);
}

#[test]
fn selected_exports_skip_unreferenced_generic_and_do_not_expose_unselected_methods() {
    let manifest_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["Regex::new", "Regex::is_match"]
"#;
    let (manifest, target) =
        FinchManifest::parse_str(manifest_src, Some("aarch64-apple-darwin")).unwrap();
    let ctx = ExtractContext::new(target, []);
    let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

    let resolved = resolve_exports("sample", &manifest.rust["sample"], &inv)
        .expect("selected export should ignore unreferenced generic `parse<T>`");

    let exported_names: Vec<&str> = resolved
        .exported_functions
        .iter()
        .map(|f| f.rust_path.as_str())
        .collect();
    assert_eq!(exported_names, vec!["Regex::is_match", "Regex::new"]);

    // Pulling in `Regex` for `Regex::new` must NOT expose `Regex::find_first`.
    assert!(
        resolved
            .unselected_public_functions
            .iter()
            .any(|f| f.rust_path == "Regex::find_first")
    );

    let exported_types: Vec<&str> = resolved
        .exported_types
        .iter()
        .map(|t| t.rust_path.as_str())
        .collect();
    assert_eq!(exported_types, vec!["Error", "Regex"]);
}

#[test]
fn whole_crate_export_rejects_generic_with_explicit_diagnostic_naming_item() {
    let manifest_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = "*"
"#;
    let (manifest, target) =
        FinchManifest::parse_str(manifest_src, Some("aarch64-apple-darwin")).unwrap();
    let ctx = ExtractContext::new(target, []);
    let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

    let err = resolve_exports("sample", &manifest.rust["sample"], &inv)
        .expect_err("whole-crate export must reject unsupported generic `parse<T>`");

    match err {
        BindgenError::UnsupportedWholeCrateItems { package, items } => {
            assert_eq!(package, "sample");
            assert!(
                items.iter().any(|i| i.rust_path == "parse"),
                "diagnostic must explicitly name `parse`: {items:?}"
            );
        }
        other => panic!("expected UnsupportedWholeCrateItems, got {other:?}"),
    }
}

#[test]
fn selected_exports_reject_missing_and_private_items() {
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

    let missing_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["does_not_exist"]
"#;
    let (m, _) = FinchManifest::parse_str(missing_toml, Some("aarch64-apple-darwin")).unwrap();
    assert!(matches!(
        resolve_exports("sample", &m.rust["sample"], &inv),
        Err(BindgenError::MissingExport { ref rust_path, .. }) if rust_path == "does_not_exist"
    ));

    let private_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["private_add"]
"#;
    let (m, _) = FinchManifest::parse_str(private_toml, Some("aarch64-apple-darwin")).unwrap();
    assert!(matches!(
        resolve_exports("sample", &m.rust["sample"], &inv),
        Err(BindgenError::PrivateExport { ref rust_path, .. }) if rust_path == "private_add"
    ));
}

#[test]
fn reads_the_type_after_a_struct_pattern() {
    let source = "pub fn area(Size { width: w, height: h }: Size) -> i64 { w * h }";
    let context = ExtractContext::new(SupportedTarget::LinuxArm64, []);
    let inventory = parse_rust_source("shapes", source, &context).unwrap();
    let params = &inventory.functions["area"].params;
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].ty, RustType::Opaque("Size".to_string()));
}

#[test]
fn a_constant_method_can_name_its_calling_convention() {
    let source = r#"
            pub struct Size;
            impl Size {
                pub const extern "C" fn side() -> i64 { 1 }
            }
        "#;
    let context = ExtractContext::new(SupportedTarget::LinuxArm64, []);
    let inventory = parse_rust_source("shapes", source, &context).unwrap();
    assert!(inventory.functions["Size::side"].is_pub);
}

#[test]
fn an_explicit_inventory_resolves_like_a_scanned_crate() {
    let inv_v1 = ExplicitInventory::from_toml_str(
        r#"
crate_name = "stats"
crate_version = "0.1.0"

[[functions]]
path = "mean"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "f64"

[[functions]]
path = "count"
params = [{ name = "a", ty = "i64" }]
return_type = "i64"
"#,
    )
    .unwrap()
    .into_inventory();

    let inv_v2 = ExplicitInventory::from_toml_str(
        r#"
crate_name = "stats"
crate_version = "0.2.0"

[[functions]]
path = "mean"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "Option<f64>"

[[functions]]
path = "median"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "Option<f64>"
"#,
    )
    .unwrap()
    .into_inventory();

    let cfg_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.stats]
path = "../stats"
exports = "*"
"#;
    let (m, _) = FinchManifest::parse_str(cfg_toml, Some("aarch64-apple-darwin")).unwrap();
    let r1 = resolve_exports("stats", &m.rust["stats"], &inv_v1).unwrap();
    let r2 = resolve_exports("stats", &m.rust["stats"], &inv_v2).unwrap();

    let exports = |resolved: &ResolvedExports| -> Vec<(String, RustType)> {
        resolved
            .exported_functions
            .iter()
            .map(|f| (f.rust_path.clone(), f.return_type.clone()))
            .collect()
    };
    let optional = RustType::Option(Box::new(RustType::F64));
    assert_eq!(r1.crate_version.as_deref(), Some("0.1.0"));
    assert_eq!(
        exports(&r1),
        [
            ("count".to_string(), RustType::I64),
            ("mean".to_string(), RustType::F64),
        ]
    );
    assert_eq!(
        exports(&r2),
        [
            ("mean".to_string(), optional.clone()),
            ("median".to_string(), optional),
        ]
    );
    assert_eq!(
        r2.exported_functions[0].params[0].ty,
        RustType::ByteSliceRef
    );
}

#[test]
fn cfg_feature_and_target_filtering_works() {
    let src = r#"
#[cfg(feature = "extra")]
pub fn extra_fn(x: i64) -> i64 { x }

#[cfg(target_os = "macos")]
pub fn macos_only() -> i64 { 1 }

#[cfg(target_os = "linux")]
pub fn linux_only() -> i64 { 2 }
"#;
    let mac_no_feat = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv1 = parse_rust_source("plat", src, &mac_no_feat).unwrap();
    assert!(inv1.functions.contains_key("macos_only"));
    assert!(!inv1.functions.contains_key("linux_only"));
    assert!(!inv1.functions.contains_key("extra_fn"));

    let linux_with_feat = ExtractContext::new(SupportedTarget::LinuxArm64, ["extra".to_string()]);
    let inv2 = parse_rust_source("plat", src, &linux_with_feat).unwrap();
    assert!(!inv2.functions.contains_key("macos_only"));
    assert!(inv2.functions.contains_key("linux_only"));
    assert!(inv2.functions.contains_key("extra_fn"));
}

#[test]
fn an_inner_cfg_filters_the_next_method_but_no_module_item() {
    let src = r#"
#![cfg(target_os = "linux")]
pub fn after_inner() -> i64 { 1 }

pub struct Handle;
impl Handle {
    #![cfg(target_os = "linux")]
    pub fn first(&self) -> i64 { 1 }
    #[cfg(target_os = "linux")]
    pub fn second(&self) -> i64 { 2 }
    pub fn third(&self) -> i64 { 3 }
}
"#;
    let mac = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = parse_rust_source("plat", src, &mac).unwrap();
    assert!(inv.functions["after_inner"].is_pub);
    assert_eq!(
        inv.functions.keys().collect::<Vec<_>>(),
        ["Handle::third", "after_inner"]
    );
}

#[test]
fn only_a_shared_borrow_of_the_owner_may_have_a_builtin_name() {
    let parse = |raw| RustType::parse(raw, Some("String"), &[]);
    assert_eq!(parse("&String"), RustType::OpaqueRef("String".into()));
    assert_eq!(
        parse("&mut String"),
        RustType::Unsupported("&mut String".into())
    );
    assert_eq!(parse("&i64"), RustType::Unsupported("&i64".into()));
    assert_eq!(parse("&'a mut Self"), RustType::SelfMutRef);
    assert_eq!(parse("&Self"), RustType::SelfRef);
    assert_eq!(parse("&mut str"), RustType::Unsupported("&mut str".into()));
    assert_eq!(parse("&mut Regex"), RustType::OpaqueMutRef("Regex".into()));
}

#[test]
fn metadata_helper_preserves_raw_hyphenated_package_name() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"my-adapter\"\nversion = \"1.2.3\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn ping() -> i64 { 1 }\n",
    )
    .unwrap();

    let raw = read_cargo_package_metadata(tmp.path()).unwrap();
    assert_eq!(
        raw.as_ref().and_then(|m| m.name.as_deref()),
        Some("my-adapter")
    );
    assert_eq!(
        raw.as_ref().and_then(|m| m.version.as_deref()),
        Some("1.2.3")
    );

    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = extract_crate_inventory(tmp.path(), &ctx).unwrap();
    assert_eq!(inv.crate_name, "my_adapter");
    assert_eq!(inv.crate_version.as_deref(), Some("1.2.3"));
}

#[test]
fn receiver_parser_handles_lifetimes_and_rejects_glued_mutself() {
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let src = r#"
        pub struct Widget;
        impl Widget {
            pub fn by_ref<'a>(&'a self) -> i64 { 1 }
            pub fn by_mut<'a>(&'a mut self) -> i64 { 2 }
            pub fn glued(x: &mutself) -> i64 { let _ = x; 3 }
        }
    "#;
    let inv = parse_rust_source("widgets", src, &ctx).unwrap();
    assert_eq!(
        inv.functions["Widget::by_ref"].receiver,
        ReceiverKind::SharedRef
    );
    assert_eq!(
        inv.functions["Widget::by_mut"].receiver,
        ReceiverKind::MutRef
    );
    assert_eq!(inv.functions["Widget::glued"].receiver, ReceiverKind::None);
}

/// The line, the columns of the name and the doc of an item.
fn place(source: &Option<RustItemSource>) -> (usize, std::ops::Range<usize>, Option<&str>) {
    let source = source.as_ref().expect("a scanned item has a source");
    (source.line, source.columns.clone(), source.doc.as_deref())
}

#[test]
fn the_place_of_a_raw_identifier_is_the_name_behind_its_prefix() {
    let src = "pub fn r#type() -> i64 { 0 }\npub struct r#Match;\n";
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = parse_rust_source("raw", src, &ctx).expect("parse ok");

    // `type` stands in columns 9 to 13. The range does not stop inside it.
    assert_eq!(place(&inv.functions["type"].source), (1, 9..13, None));
    assert_eq!(place(&inv.types["Match"].source), (2, 13..18, None));
}

#[test]
fn records_where_the_bound_item_stands_and_its_doc_comment() {
    // A line scanner would stop at the first `Handle` and the first `get`,
    // count the braces in the string and miss the doc above the attribute.
    let src = r#"mod hidden {
    /// Not this one.
    struct Handle;
    impl Handle {
        /// Nor this.
        fn get(&self) -> i64 { 0 }
    }
}
const TEXT: &str = "{{{
";
/// Never built here.
#[cfg(windows)]
pub fn count() -> i64 { 0 }
pub mod shape {
    //// A frame, not a doc.
    /// Holds a number.
    ///
    /// Second paragraph.
    #[derive(Debug)]
    /// After the attribute.
    pub struct Handle { n: i64 }
    impl Handle {
        /* é𝄞 */ pub fn get(&self) -> i64 { self.n }
    }
}
// An ordinary comment.
pub fn count() -> i64 { 1 }
pub use shape::Handle as Grip;
"#;
    let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
    let inv = parse_rust_source("places", src, &ctx).expect("parse ok");

    assert_eq!(
        place(&inv.types["hidden::Handle"].source),
        (3, 11..17, Some("Not this one."))
    );
    let doc = "Holds a number.\n\nSecond paragraph.\nAfter the attribute.";
    assert_eq!(
        place(&inv.types["shape::Handle"].source),
        (21, 15..21, Some(doc))
    );
    // A re-export leads to the declaration, under either name.
    assert_eq!(inv.types["Grip"].source, inv.types["shape::Handle"].source);
    assert_eq!(
        inv.functions["Grip::get"].source,
        inv.functions["shape::Handle::get"].source
    );
    // `é` is one UTF-16 unit and `𝄞` is two. In bytes the name starts at 28.
    assert_eq!(
        place(&inv.functions["shape::Handle::get"].source),
        (23, 25..28, None)
    );
    assert_eq!(place(&inv.functions["count"].source), (27, 7..12, None));
    let file = inv.functions["count"].source.as_ref().map(|s| &s.file);
    assert_eq!(file, Some(&std::path::PathBuf::from("src/lib.rs")));
}
