//! `finch` and `finchc` read `finch.toml` through one schema, so a manifest
//! passes or fails in both, and for the same reason.

use std::path::Path;

use finch_bindgen::BindgenError;
use finch_pkg::parse_manifest;
use finch_project::FinchManifest;

const TABLE: &str = "expected a table such as `{ path = \"../name\" }` or `{ from = \"source\" }`";

fn both(tables: &str) -> (Result<(), String>, Result<(), String>) {
    let source = format!("[package]\nname = \"demo\"\nversion = \"0.1.0\"\n{tables}");
    let finch = parse_manifest(Path::new("/w/finch.toml"), &source);
    let finchc = FinchManifest::parse_str(&source, Some("aarch64-apple-darwin"));
    (
        finch.map(drop).map_err(|error| error.to_string()),
        // `finchc` prints the failure as the binding generator words it.
        finchc
            .map(drop)
            .map_err(|error| BindgenError::from(error).to_string()),
    )
}

#[test]
fn both_tools_refuse_a_manifest_for_the_same_reason() {
    let cases = [
        ("[dependencies]\nx = [\"../x\"]\n", TABLE),
        ("[dependencies]\nx = 3\n", TABLE),
        ("[dependencies]\nx = { path = \"../x\", nope = 1 }\n", TABLE),
        ("[workspace.dependencies]\nx = [\"x\"]\n", TABLE),
        (
            "[workspace.dependencies]\nx = { path = \"x\", workspace = true }\n",
            TABLE,
        ),
        (
            "[dependencies]\nx = { path = \"../x\", from = \"s\" }\n",
            "cannot specify both `path` and `from`",
        ),
        (
            "[dev-dependencies]\nx = { path = \"../x\", from = \"s\" }\n",
            "cannot specify both `path` and `from`",
        ),
        (
            "[workspace.dependencies]\nx = { path = \"x\", from = \"s\" }\n",
            "cannot specify both `path` and `from`",
        ),
        (
            "[dependencies]\nx = { workspace = false }\n",
            "`workspace = false` requires a local `path = \"...\"` or `from = \"...\"`",
        ),
        (
            "[dependencies]\nx = { workspace = true, path = \"../x\" }\n",
            "cannot specify both `workspace = true` and `path`",
        ),
        (
            "[dependencies]\nx = { workspace = true, version = \"1\" }\n",
            "`version = \"1\"` has no effect",
        ),
        (
            "[workspace]\nversion = \"x\"\n",
            "`version = \"x\"`: `x` is not a version",
        ),
        (
            "[release]\nwithdrawn = [\"junk\"]\n",
            "`withdrawn` in `[release]`: `junk` is not a version",
        ),
        (
            "[files]\nassets = \"../up\"\n",
            "`assets = \"../up\"` in `[files]` must be a folder",
        ),
    ];
    for (tables, reason) in cases {
        let (finch, finchc) = both(tables);
        for (tool, result) in [("finch", finch), ("finchc", finchc)] {
            let error = result.expect_err(tables);
            assert!(error.contains(reason), "{tool} on {tables}: {error}");
        }
    }
}

#[test]
fn both_tools_accept_the_same_dependency_entries() {
    for tables in [
        "[dependencies]\nx = { path = \"../x\" }\n",
        "[dependencies]\nx = { workspace = true }\n",
        "[dependencies]\nx = { workspace = false, path = \"../x\" }\n",
        "[workspace.dependencies]\nx = { path = \"x\" }\n",
    ] {
        let (finch, finchc) = both(tables);
        assert_eq!((finch, finchc), (Ok(()), Ok(())), "{tables}");
    }
}

/// `finch` knows at once that it has no registry. `finchc` says so when it
/// resolves the dependency, with its own error.
#[test]
fn finch_keeps_its_messages_and_the_order_of_its_checks() {
    let registry =
        "third-party registry dependencies are deferred: `a = \"1.0\"` in `demo` (`/w/finch.toml`)";
    let (finch, finchc) = both("[dependencies]\na = \"1.0\"\nb = { workspace = false }\n");
    assert!(finch.unwrap_err().starts_with(registry));
    assert_eq!(
        finchc.unwrap_err(),
        "invalid `finch.toml` configuration: invalid dependency `b`: `workspace = false` requires a local `path = \"...\"` or `from = \"...\"`"
    );
    let (finch, finchc) = both("[dependencies]\na = \"1.0\"\n");
    assert!(finch.unwrap_err().starts_with(registry));
    assert_eq!(finchc, Ok(()));

    let (finch, _) = both("[workspace.dependencies]\nx = { path = \"x\", from = \"s\" }\n");
    assert_eq!(
        finch.unwrap_err(),
        "invalid dependency `x` in `[workspace.dependencies]` (`/w/finch.toml`): cannot specify both `path` and `from`"
    );
    let workspace = parse_manifest(
        Path::new("/w/finch.toml"),
        "[workspace]\nmembers = [\"a\"]\n",
    );
    assert!(workspace.is_ok_and(|manifest| manifest.package.is_none()));
    let neither = parse_manifest(Path::new("/w/finch.toml"), "").unwrap_err();
    assert_eq!(
        neither.to_string(),
        "manifest `/w/finch.toml` must declare `[package]`, `[workspace]`, or both"
    );
}
