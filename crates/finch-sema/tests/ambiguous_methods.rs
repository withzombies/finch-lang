//! Two traits with a method of one name. No import decides which one is called.

use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package};

/// `app` beside `one` and `two`, which each have a trait with `who`, and
/// `thing`, which implements both.
fn errors(app: &str) -> Vec<(String, String)> {
    let mut input = PackageInput::single_file("src/app.finch", app);
    let module = |name: &str, source: &str| ModuleInput {
        name: name.into(),
        package_name: None,
        files: vec![(format!("src/{name}.finch"), source.into())],
    };
    input.modules.extend([
        module(
            "one",
            "pub trait One { func who() -> String\n static func kind() -> Int { 1 } }",
        ),
        module(
            "two",
            "pub trait Two { func who() -> String\n static func kind() -> Int { 2 } }",
        ),
        module(
            "thing",
            "import one
             import two
             pub trait Both: one.One & two.Two {}
             trait Hidden { func size() -> Int }
             pub trait Shown { func size() -> Int }
             pub struct Thing {}
             impl one.One for Thing { func who() -> String { \"one\" } }
             impl two.Two for Thing { func who() -> String { \"two\" } }
             impl Both for Thing {}
             impl Hidden for Thing { func size() -> Int { 1 } }
             impl Shown for Thing { func size() -> Int { 2 } }
             pub func make() -> Thing { Thing() }",
        ),
    ]);
    let out = check_package(&input, SemaConfig::default());
    let found = out.diagnostics.diagnostics().iter();
    let found = found.filter(|d| d.is_error()).map(|d| {
        let code = d.code.map(|c| c.to_string()).unwrap_or_default();
        let help = d.suggestions.first().map(|s| s.message.clone());
        (code, format!("{}\n{}", d.message, help.unwrap_or_default()))
    });
    found.collect()
}

#[test]
fn an_import_does_not_choose_the_trait() {
    for imports in [
        "",
        "import one\n",
        "import two\n",
        "import one\nimport two\n",
    ] {
        for call in [
            "func show() -> String { thing.make().who() }",
            "func show<T: thing.Both>(_ t: T) -> String { t.who() }",
            "func show(_ t: any thing.Both) -> String { t.who() }",
            "func show<T: thing.Both>(_ t: T) -> Int { T.kind() }",
            "func show() -> Int { thing.Thing.kind() }",
        ] {
            let found = errors(&format!("{imports}import thing\n{call}"));
            assert_eq!(found.len(), 1, "{imports}{call}\n{found:#?}");
            assert_eq!(found[0].0, "E0278");
            assert!(
                found[0].1.contains("(provided by traits: One, Two)"),
                "{found:#?}"
            );
            assert!(found[0].1.contains("`<T: One>`"), "{found:#?}");
        }
    }
}

#[test]
fn a_bound_with_one_of_them_chooses() {
    for call in [
        "func show<T: one.One>(_ t: T) -> String { t.who() }",
        "func show<T: one.One>(_ t: T) -> Int { T.kind() }",
        "func show(_ t: any two.Two) -> String { t.who() }",
        "func show() -> String { let t: any two.Two = thing.make()
            return t.who() }",
        // An implementation for every `T` does not compete with the bound.
        "trait Third { func who() -> String }
         impl<T: one.One> Third for T { func who() -> String { \"third\" } }
         func show<T: one.One>(_ t: T) -> String { t.who() }",
    ] {
        let source = format!("import one\nimport two\nimport thing\n{call}");
        assert_eq!(errors(&source), [], "{call}");
    }
}

#[test]
fn a_private_trait_of_another_module_does_not_take_part() {
    assert_eq!(
        errors("import thing\nfunc size() -> Int { thing.make().size() }"),
        []
    );
}

/// `Lower` has both methods too, and the call fits both, so it is no advice.
#[test]
fn the_help_names_a_trait_that_works() {
    let found = errors(
        "trait Upper { func who() -> String }
         trait Lower: Upper { func who(loudly: Bool = false) -> String }
         func show<T: Lower>(_ t: T) -> String { t.who() }",
    );
    assert!(found.len() == 1 && found[0].0 == "E0278", "{found:#?}");
    assert!(found[0].1.contains("`<T: Upper>`"), "{found:#?}");
}
