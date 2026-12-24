// cfg(sanitize) itself requires nightly, even to parse it on stable.
// Cargo exposes rustc's active sanitizers to build scripts in both cases.
fn main() -> std::io::Result<()> {
    // src/lib.rs exports this stamp, and finchc compares it with its own.
    finch_stamp::emit_for_build_script()?;
    println!("cargo::rustc-check-cfg=cfg(finch_sanitize, values(\"address\", \"thread\"))");
    let enabled = std::env::var("CARGO_CFG_SANITIZE").unwrap_or_default();
    for kind in enabled.split(',') {
        if matches!(kind, "address" | "thread") {
            println!("cargo::rustc-cfg=finch_sanitize=\"{kind}\"");
        }
    }
    Ok(())
}
