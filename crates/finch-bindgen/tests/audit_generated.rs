//! Generate the actual C-ABI boundary for the unsafe-site audit. The checker
//! reads these files as Rust, separately from the string templates in bindgen.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use finch_bindgen::{
    ExtractContext, ShimGenOptions, generate_package_binding_from_inventory, parse_rust_source,
};
use finch_project::FinchManifest;
use std::{fs, path::PathBuf};

const TARGET: &str = include_str!("fixtures/audit_target.rs");

fn generate(tokio: bool) -> String {
    let runtime = if tokio { "runtime = \"tokio\"" } else { "" };
    let toml = format!(
        r#"
[package]
name = "app"
version = "0.1.0"

[rust.audit]
crate = "audit"
path = "../audit"
exports = "*"
send_types = ["Handle"]
{runtime}
"#
    );
    let (manifest, target) = FinchManifest::parse_str(&toml, Some("aarch64-apple-darwin")).unwrap();
    let inventory = parse_rust_source("audit", TARGET, &ExtractContext::new(target, [])).unwrap();
    let binding = generate_package_binding_from_inventory(
        "audit",
        &manifest.rust["audit"],
        &inventory,
        target,
        &ShimGenOptions::default(),
    )
    .unwrap();
    assert_eq!(binding.summary.functions.len(), 14);
    assert_eq!(binding.summary.types.len(), 1);
    binding.shim_crate.lib_rs
}

#[test]
fn audit_generated_shims() {
    let destination = std::env::var_os("FINCH_BINDGEN_AUDIT_DIR").map(PathBuf::from);
    for (file, tokio) in [("standalone.rs", false), ("tokio.rs", true)] {
        let source = generate(tokio);
        for body in [
            include_str!("../src/shim_gen/handles.rs"),
            include_str!("../src/shim_gen/output.rs"),
            include_str!("../src/shim_gen/owned_buf.rs"),
            include_str!("../../finch-abi/src/shim_buf.rs"),
            include_str!("../src/shim_gen/spans.rs"),
            include_str!("../src/shim_gen/slice_guard.rs"),
            include_str!("../src/shim_gen/free_guard.rs"),
            include_str!("../src/future_poll.rs"),
            include_str!("../src/future_slot.rs"),
        ] {
            assert_eq!(
                source.matches(body).count(),
                1,
                "missing or duplicated kernel in {file}"
            );
        }
        assert_eq!(source.contains("mod __finch_tokio"), tokio);
        assert!(source.contains("pub struct FinchTypeDesc"));
        assert!(source.contains("pub extern \"C\" fn __finch_rust_audit_scalar("));
        assert!(source.contains("pub unsafe extern \"C\" fn __finch_rust_audit_input("));
        if let Some(dir) = &destination {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(file), source).unwrap();
        }
    }
}
