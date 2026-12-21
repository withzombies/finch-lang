// cfg(sanitize) itself requires nightly, even to parse it on stable.
// Cargo exposes rustc's active sanitizers to build scripts in both cases.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(finch_sanitize, values(\"address\", \"thread\"))");
    let enabled = std::env::var("CARGO_CFG_SANITIZE").unwrap_or_default();
    for kind in enabled.split(',') {
        if matches!(kind, "address" | "thread") {
            println!("cargo::rustc-cfg=finch_sanitize=\"{kind}\"");
        }
    }
}
