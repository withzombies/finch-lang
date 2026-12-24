// The compiler refuses a runtime that was built from other sources.
fn main() -> std::io::Result<()> {
    println!("cargo::rerun-if-changed=build.rs");
    finch_stamp::emit_for_build_script()
}
