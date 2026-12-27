//! Writes the compiler's tables of runtime functions from the exported
//! functions of `finch-rt`, and fails while a table in the checkout differs.
//!
//! ```sh
//! FINCH_WRITE_TABLES=1 cargo test --locked -p finch-exports
//! ```
//!
//! It reads the source, so it needs neither the runtime nor the compiler and
//! works while one of them does not build. A test in `finch-rt` compares the
//! result with the types that rustc sees.

mod rows;
mod source;

use std::path::Path;

const COMMAND: &str = "FINCH_WRITE_TABLES=1 cargo test --locked -p finch-exports";

/// `finch-rt` can be built for these. Each has to export the same functions.
const TARGETS: [source::Target; 3] = [
    source::Target::new("macos", "aarch64"),
    source::Target::new("linux", "aarch64"),
    source::Target::new("linux", "x86_64"),
];

#[test]
fn the_tables_are_those_of_the_exported_functions() -> Result<(), String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut tables = Vec::new();
    for target in TARGETS {
        let source = source::Source::read(&crates, target)?;
        tables.push(rows::files(&source, COMMAND)?);
    }
    let first = tables.pop().ok_or("no target")?;
    for (other, target) in tables.iter().zip(TARGETS) {
        for (one, two) in first.iter().zip(other) {
            let difference = first_difference(&one.1, &two.1);
            assert_eq!(difference, None, "{target:?} exports other functions");
        }
    }
    for (name, table) in first {
        let path = crates.join(name);
        if std::env::var_os("FINCH_WRITE_TABLES").is_some() {
            std::fs::write(&path, table).map_err(|e| format!("{}: {e}", path.display()))?;
            continue;
        }
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let difference = first_difference(&old, &table);
        assert_eq!(difference, None, "crates/{name} is stale. Run\n{COMMAND}");
    }
    Ok(())
}

/// A crate that calls the runtime by its C names writes the signatures again,
/// and the linker compares only the names.
#[test]
fn a_declaration_of_a_runtime_function_has_its_signature() -> Result<(), String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for target in TARGETS {
        let runtime = source::Source::read(&crates, target)?;
        rows::check_imports(&runtime, &runtime)?;
        let adapters = source::Source::read_caller(&crates, "finch-runtime", target)?;
        assert!(!adapters.imports.is_empty());
        rows::check_imports(&runtime, &adapters)?;
    }
    Ok(())
}

#[test]
fn a_wrong_declaration_of_a_runtime_function_is_an_error() -> Result<(), String> {
    let of = |text: &str| source::Source::of(text, TARGETS[0]);
    let runtime = of(r#"
        type Notify = extern "C" fn(u64);
        #[unsafe(no_mangle)]
        pub extern "C" fn rt_a(key: u64, run: Option<Notify>) -> bool { true }
    "#)?;
    for (declared, message) in [
        ("fn rt_a(key: u64, run: Notify) -> bool;", None),
        (
            r#"#[link_name = "rt_a"] fn a(k: i64, r: Notify) -> bool;"#,
            None,
        ),
        ("fn getpid() -> Pid;", None),
        ("fn rt_a(key: u64, run: Notify) -> u8;", Some("declared as")),
        (
            "fn rt_a(run: Notify, key: u64) -> bool;",
            Some("declared as"),
        ),
        (
            r#"#[link_name = "rt_a"] fn a(key: u64) -> bool;"#,
            Some("declared as"),
        ),
        ("fn rt_b();", Some("does not export it")),
    ] {
        for text in [
            format!(r#"type Notify = extern "C" fn(u64); unsafe extern "C" {{ {declared} }}"#),
            format!(
                r#"type Notify = extern "C" fn(u64); fn f() {{ unsafe extern "C" {{ {declared} }} }}"#
            ),
        ] {
            let error = rows::check_imports(&runtime, &of(&text)?).err();
            let expected = message.is_none_or(|message| {
                let found = error.as_ref();
                found.is_some_and(|error| error.contains(message))
            });
            assert!(
                expected && error.is_some() == message.is_some(),
                "{text}\n{error:?}"
            );
        }
    }
    Ok(())
}

/// The number and both versions of the first line that differs.
fn first_difference<'a>(one: &'a str, two: &'a str) -> Option<(usize, &'a str, &'a str)> {
    let (mut ones, mut twos) = (one.lines(), two.lines());
    for number in 1.. {
        match (ones.next(), twos.next()) {
            (None, None) => break,
            (one, two) if one == two => {}
            (one, two) => return Some((number, one.unwrap_or(""), two.unwrap_or(""))),
        }
    }
    None
}

/// The tables of a runtime that consists of this text.
fn table_of(runtime: &str) -> Result<String, String> {
    let source = source::Source::of(runtime, TARGETS[1])?;
    let files = rows::files(&source, COMMAND)?;
    let rows = files.iter().take(2).flat_map(|(_, text)| text.lines());
    let rows = rows.filter(|line| line.starts_with("    ") && line.contains("rt_"));
    Ok(rows.map(str::trim).collect::<Vec<_>>().join("\n"))
}

#[test]
fn a_signature_and_its_facts_make_a_row() {
    let runtime = r#"
        pub struct Object { header: ObjHeader, size: i64 }
        type Handle = *mut Object;
        #[unsafe(no_mangle)]
        pub extern "C" fn rt_b(size: usize, call: Option<Call>, one: *const ElemOps) {}
        type Call = unsafe extern "C" fn(u64, *mut u8) -> u8;
        #[unsafe(no_mangle)]
        pub extern "C" fn rt_d(text: *const BufferHeader, raw: *mut Raw, byte: u8) -> bool { true }
        #[runtime(parks, takes(0), fails(Io))]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn rt_a(object: Handle, line: u32, message: *mut Handle) -> i32 { 0 }
        #[cfg(target_os = "macos")]
        #[unsafe(no_mangle)]
        pub extern "C" fn rt_mac() {}
        mod inner {
            buffer_export! {
                /// Text.
                #[builtin("a", "b", Allocate, names_caller, labels(at, most))]
                fn rt_c(text: raw_text, at: i64, limited: present, most: i64)
                    out(found: Present, a: i64, b: NewBytes; c: Flag, d: NewText)
                    -> Failed => find, 1;
            }
        }
    "#;
    let expected = concat!(
        r#"RT_A(Object, I32, Slot(&Object)) -> I32 = "rt_a", parks, takes(0), fails(Io);"#,
        "\n",
        r#"RT_B(I64, Code(2), Elems) = "rt_b";"#,
        "\n",
        r#"RT_D(Buffer, Ptr, I8) -> Bool = "rt_d";"#,
        "\n",
        r#"rt_c ["a", "b"] (Text, Int as at, Optional(&Int) as most) -> "#,
        r#"Fallible(&Optional(&Tuple(&[Tuple(&[Int, Bytes]), Tuple(&[Bool, Text])]))), "#,
        r#"Allocate + names_caller;"#,
    );
    assert_eq!(table_of(runtime).as_deref(), Ok(expected));
}

/// The generator never guesses. What it does not know stops it.
#[test]
fn an_unknown_word_or_type_is_an_error() {
    let export = r#"#[unsafe(no_mangle)] pub extern "C" fn rt_a"#;
    let native = r#"#[builtin("a", Pure)] #[unsafe(no_mangle)] pub extern "C" fn rt_a"#;
    for (runtime, message) in [
        (format!("{export}(a: Unknown) {{}}"), "no type `Unknown`"),
        (format!("{export}(a: *const [u8]) {{}}"), "one C value"),
        (format!("{export}(a: &str) {{}}"), "one C value"),
        (format!("{export}(a: (i64, i64)) {{}}"), "one C value"),
        (
            format!("type A = i64; mod m {{ type A = i32; }} mod n {{ {export}(a: A) {{}} }}"),
            "`A` has two meanings",
        ),
        (
            format!("#[runtime(park)] {export}() {{}}"),
            "unknown fact `park`",
        ),
        (
            format!("#[runtime(takes(1))] {export}(a: i64) {{}}"),
            "no argument 1",
        ),
        (
            format!("#[runtime(fails(Io))] {export}(a: i64) {{}}"),
            "a checked call",
        ),
        ("#[runtime(parks)] fn rt_a() {}".into(), "is not exported"),
        (format!("{native}(a: u8) -> i64 {{ 0 }}"), "in Finch"),
        (format!("{native}(a: i64) -> *mut Object {{}}"), "in Finch"),
        (format!("{native}(a: i64) {{}}"), "a result"),
        (
            format!(r#"#[builtin("a")] {export}() -> i64 {{ 0 }}"#),
            "one effect",
        ),
        (
            format!(r#"#[builtin("a", Pure, labels(b))] {export}(a: i64) -> i64 {{ 0 }}"#),
            "no argument `b`",
        ),
        (
            r#"buffer_export! { #[builtin("a", Pure)] fn rt_a(a: input) -> i64 => f; }"#.into(),
            "unknown kind `input`",
        ),
        (
            r#"buffer_export! { #[builtin("a", Pure)] fn rt_a() out(a: i64) -> i64 => f, 0; }"#
                .into(),
            "output slots",
        ),
        (
            "macro_rules! m { () => { #[unsafe(no_mangle)] fn rt_a() {} } }".into(),
            "write the export out",
        ),
        (
            "impl A { #[unsafe(no_mangle)] extern \"C\" fn rt_a() {} }".into(),
            "write the export out",
        ),
        (format!("#[cfg(unheard)] {export}() {{}}"), "cfg"),
        (
            format!("{export}() {{}} mod m {{ {export}() {{}} }}"),
            "twice",
        ),
        (export.replace("rt_a", "other") + "() {}", "`rt_`"),
    ] {
        let error = table_of(&runtime).expect_err(&runtime);
        assert!(error.contains(message), "{runtime}\n{error}");
    }
}
