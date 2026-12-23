//! The `==` or `hash` of a key finishes before a cancellation from outside
//! stops its task, also when it opens a scope or sets a time limit.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

fn finishes(release: bool) {
    let source = include_str!("../../../stress/key_callbacks.finch");
    let (_dir, program) = common::build_finch_profile("key_callbacks", source, release);
    let out = common::run_bounded(&mut Command::new(&program), Duration::from_secs(60));
    let printed = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        printed, "ok key_callbacks every key was stored and every limit arrived\n",
        "{}: {errors}",
        out.status
    );
    assert!(out.status.success(), "{}: {errors}", out.status);
}

#[test]
fn keys_finish_in_a_debug_build() {
    finishes(false);
}

#[test]
fn keys_finish_in_a_release_build() {
    finishes(true);
}
