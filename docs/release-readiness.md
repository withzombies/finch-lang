# Finch 1.0 readiness

Use this page to decide whether a particular commit can ship. The
[release workflow](releasing.md) packages a candidate. Passing the build
alone cannot tell us whether the language and library are ready.

## What blocks a release

- A compiler abort, hang, internal diagnostic or wrong result from a
  supported program. A bad input must produce a source location and an
  actionable diagnostic. Track crashes in the editor, formatter and
  compiler alike. Keep the smallest input that reproduces each failure.
- A disagreement between debug and optimized behavior outside documented
  differences such as `assert`. For supported MIR operations compare the
  interpreter too. Check output and resource lifetime as well as exit status.
- A standard library operation that loses data, silently retries an
  unsafe operation, misreports success or retains a resource after the
  promised cleanup point. Cover empty and exact limits, invalid input,
  partial I/O, cancellation and errors during cleanup.
- A failed verification job, an unexplained intermittent failure, a
  broken installation or a public example that fails with the shipped
  toolchain. Record the failing commit and target. A successful retry
  by itself does not resolve a failure.

## Candidate checks

| Area | Evidence to review for this commit |
| --- | --- |
| Front end and diagnostics | [Located rejection tests](../crates/finchc/tests/compiler_diagnostics.rs), [incomplete editor inputs](../stress/README.md#incomplete-editor-input), forward references, nested expressions and generic specialization |
| Code generation | [Native stress suites](../stress/README.md), verified MIR, comparison of debug and optimized programs, Rust callbacks |
| Runtime | Native assembly checks, Miri under both borrow models, Kani proofs, [stack growth and reuse](verification-report.md#growing-a-small-task-stack), [cancellation and syscall traces](../stress/README.md#trace-the-runtime), final-release tests |
| Standard library | Every module's tests on three native hosts, [cases from three projects per module](../stress/stdlib/reference/README.md), [resource audit](../guide/src/stdlib/resource-lifetimes.md), [differential checks](../stress/README.md#standard-library-reference-checks), [offline conformance suites](../stress/stdlib/conformance/README.md) and integration tests |
| Developer experience | Executable guide examples, generated API catalog, language server, formatting, lint fixes and the example projects |
| Distribution | Clean package tests, versions and checksums for all three hosts, release rehearsal |

Run the [repository checks](../AGENTS.md#build-and-test-from-the-repository-root)
before proposing a tag. Review ignored tests and examples individually.
Link the toolchain run, failing cases, fixes, remaining limitations and
the release decision to the same commit. Update this list when a newly
discovered bug exposes a missing class of tests.

## Keeping local verification small

Repeated debug builds, test binaries and proof runs can fill `target/`.
Check `du -sh target/*` before deleting anything. To use the same compact
builds as toolchain CI, set these variables in the shell running the
checks, before the first build.

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
```

This trades incremental rebuilds and Rust debug information for space.
Use a fresh shell for source-level debugging. Changing the settings midway
can leave both sets of artifacts on disk. Save the evidence you need
before a full clean, including packages in `target/dist` and failing
compiler inputs in `target/compiler-edits`.
