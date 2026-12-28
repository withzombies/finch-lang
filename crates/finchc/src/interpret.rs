//! The two Finch CLIs share one interpreter command. Check source once,
//! then lower each requested optimization profile from the same typed HIR.
use finch_abi::SupportedTarget;
use finch_diagnostics::{ColorMode, Diagnostic, DiagnosticEmitter, SourceMap};
use finch_interp::{Execution, Failure, FailureKind, Options, Stats};
use finch_mir::{Borrow, lower_typed_package};
use finch_sema::{PackageInput, SemaConfig, check_package_for};
use std::path::PathBuf;

use crate::args::{ArgError, Args, Parsed};
use crate::backend::Product;
use crate::driver::{DriverError, report_warnings, require_ok};
use crate::project::load_project_for;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InterpretArgs {
    pub path: Option<PathBuf>,
    pub release: bool,
    pub compare: bool,
    pub test: bool,
    pub filter: Option<String>,
    pub stats: bool,
    pub trace: bool,
    pub max_steps: Option<u64>,
    pub argv: Vec<String>,
}

pub fn help(tool: &str) -> String {
    format!(
        "Usage: {tool} interpret [<path>] [options] [-- <args...>]

Execute verified single-task Finch MIR without linking or running native code.
Pass a .finch file or a package. Unsupported operations stop at the call site.

  --release     Use optimized MIR and omit debug assertions
  --compare     Compare baseline and optimized MIR with the same assertions
  --test        Run the Finch @Test harness, stopping at the first failure
  --filter <s>  With --test, run only tests whose names contain <s>
  --stats       Report steps, calls and simulated allocations on stderr
  --trace       Show the last 32 executed MIR instructions on stderr
  --steps <n>   Set the instruction limit per run (default {})
",
        Options::default().max_steps
    )
}

/// `None` asks the enclosing CLI to print its command help.
pub fn parse(args: &[String]) -> Parsed<InterpretArgs> {
    let mut out = InterpretArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--release" => out.release = true,
            "--compare" => out.compare = true,
            "--test" => out.test = true,
            "--stats" => out.stats = true,
            "--trace" => out.trace = true,
            "--" => out.argv = args.remaining(),
            _ if let Some(filter) = args.value(&["--filter"])? => {
                if filter.is_empty() {
                    return Err(ArgError::InvalidValue {
                        flag: "--filter",
                        expected: "a test name or substring",
                    });
                }
                out.filter = Some(filter);
            }
            _ if let Some(count) = args.value(&["--steps"])? => {
                let steps = count.parse().ok().filter(|n| *n > 0);
                out.max_steps = Some(steps.ok_or(ArgError::InvalidValue {
                    flag: "--steps",
                    expected: "a positive integer",
                })?);
            }
            _ => args.positional(&mut out.path)?,
        }
    }
    if out.filter.is_some() && !out.test {
        return Err(ArgError::Conflict("--filter requires --test"));
    }
    Ok(Some(out))
}

/// What `args` interprets: the test harness or the program.
pub fn product(args: &InterpretArgs) -> Product {
    if args.test {
        Product::Tests
    } else {
        Product::Binary
    }
}

/// Load a file, a directory or a package with the loader of `finchc`.
pub fn execute(args: &InterpretArgs, color: ColorMode) -> Result<i32, DriverError> {
    let project = load_project_for(args.path.as_deref(), None, product(args).graph())?;
    let name = project.package_input.package_name.clone();
    execute_loaded(&project.package_input, project.target, name, args, color)
}

/// Check and run a package that the caller has loaded for the import graph
/// of `product(args)`. `package_name` is the program's first argument.
pub fn execute_loaded(
    package_input: &PackageInput,
    target: SupportedTarget,
    package_name: String,
    args: &InterpretArgs,
    color: ColorMode,
) -> Result<i32, DriverError> {
    let product = product(args);
    let config = SemaConfig { target };
    let checked = require_ok(check_package_for(package_input, config, product.graph()))?;
    let mut sema = if args.test {
        checked
    } else {
        crate::backend::require_entry(checked)?
    };
    report_warnings(&sema, color);
    if let Some(pattern) = &args.filter {
        sema.package.filter_tests(std::slice::from_ref(pattern));
    }
    if args.test && sema.package.test_cases().is_empty() {
        if let Some(pattern) = &args.filter {
            eprintln!("error: no Finch tests match {pattern:?}");
        } else {
            eprintln!("error: no @Test cases found");
        }
        return Ok(1);
    }

    let mut options = Options::default();
    if let Some(steps) = args.max_steps {
        options.max_steps = steps;
    }
    if args.trace {
        options.trace_depth = 32;
    }
    options.argv = vec![package_name];
    options.argv.extend(args.argv.iter().cloned());

    let run = |optimize: bool| -> Result<Execution, DriverError> {
        let mut mode = product.lower_options(args.release);
        mode.optimize = optimize;
        // The baseline of a comparison counts every reference, so that a
        // comparison checks lending too.
        if args.compare && !optimize {
            mode.borrow = Borrow::Off;
        }
        let mir = lower_typed_package(&sema.package, &mode).map_err(|diagnostics| {
            DriverError::MirLowering {
                source_map: sema.source_map.clone(),
                diagnostics,
            }
        })?;
        let result = finch_interp::run(mir.as_module(), &options);
        let name = if optimize { "optimized" } else { "baseline" };
        if args.stats {
            print_stats(name, result.stats);
        }
        if args.trace {
            eprintln!("MIR trace ({name}, last {} steps)", result.trace.len());
            for line in &result.trace {
                eprintln!("{line}");
            }
        }
        Ok(result)
    };

    let result = run(args.release && !args.compare)?;
    if args.compare {
        let optimized = run(true)?;
        if let Some(reason) = difference(&result, &optimized) {
            if incomplete(&result) || incomplete(&optimized) {
                eprintln!("error: MIR comparison incomplete, at least one run stopped early");
            } else {
                eprintln!("error: MIR executions disagree on {reason}");
            }
            for (name, execution) in [("baseline", &result), ("optimized", &optimized)] {
                eprintln!("  {name}: {}", summary(execution));
                if let Err(failure) = &execution.status {
                    report(&sema.source_map, failure, color);
                }
            }
            return Ok(1);
        }
    }
    print!("{}", result.stdout);
    eprint!("{}", result.stderr);
    match result.status {
        Ok(code) => Ok(code),
        Err(failure) => {
            report(&sema.source_map, &failure, color);
            Ok(1)
        }
    }
}

fn print_stats(name: &str, stats: Stats) {
    eprintln!(
        "MIR {name}: steps={}, calls={}, depth={}, allocations={}, cursors={}, peak_live={}, drops={}, retains={}",
        stats.steps,
        stats.calls,
        stats.max_depth,
        stats.allocations,
        stats.cursor_allocations,
        stats.peak_live,
        stats.drops,
        stats.retains
    );
}

fn report(sources: &SourceMap, failure: &Failure, color: ColorMode) {
    let category = match failure.kind {
        FailureKind::InvalidMir => "invalid MIR",
        FailureKind::Trap => "Finch trap",
        FailureKind::Limit => "interpreter limit",
        FailureKind::Unsupported => "unsupported in the MIR interpreter",
        FailureKind::Unhandled => "unhandled outcome",
    };
    let mut diagnostic = Diagnostic::error(format!("{category}: {}", failure.message));
    if let Some((site, callers)) = failure.stack.split_first() {
        let location = format!("{} {}", site.function, site.block);
        diagnostic = diagnostic.with_primary_label(site.span, location.clone());
        diagnostic = diagnostic.with_note(format!("{location}: {}", site.instruction));
        for caller in callers {
            let loc = sources
                .lookup_span_start(caller.span)
                .map(|(f, lc)| format!(" at {}:{lc}", f.name()))
                .unwrap_or_default();
            diagnostic = diagnostic.with_note(format!(
                "called from {} {}{loc}",
                caller.function, caller.block
            ));
        }
    }
    if failure.kind == FailureKind::Limit && failure.message.starts_with("step limit") {
        diagnostic = diagnostic.with_help("increase --steps or use --trace to inspect the loop");
    }
    eprint!(
        "{}",
        DiagnosticEmitter::new(sources, color).render(&diagnostic)
    );
}

/// An optimization may change the instruction stream and allocation counts.
/// Compare only what a Finch caller can observe.
fn incomplete(run: &Execution) -> bool {
    matches!(&run.status, Err(f) if matches!(f.kind, FailureKind::Limit | FailureKind::Unsupported))
}

// Show the first diverging text, keeping multi-byte characters intact.
fn context(value: &str, byte: usize) -> String {
    if byte == value.len() {
        return "end of output".into();
    }
    let tail = &value[value.floor_char_boundary(byte)..];
    let snippet = tail.chars().take(40).collect::<String>();
    format!("{snippet:?}")
}

fn difference(a: &Execution, b: &Execution) -> Option<String> {
    for (name, x, y) in [
        ("stdout", &a.stdout, &b.stdout),
        ("stderr", &a.stderr, &b.stderr),
    ] {
        if x != y {
            let pos = x
                .bytes()
                .zip(y.bytes())
                .position(|(l, r)| l != r)
                .unwrap_or(x.len().min(y.len()));
            return Some(format!(
                "{name} at byte {pos} (baseline {}, optimized {})",
                context(x, pos),
                context(y, pos)
            ));
        }
    }
    match (&a.status, &b.status) {
        (Ok(x), Ok(y)) if x == y => None,
        (Err(x), Err(y))
            if x.kind == y.kind
                && x.message == y.message
                && x.stack.first().map(|s| s.span) == y.stack.first().map(|s| s.span) =>
        {
            None
        }
        _ => Some("termination".into()),
    }
}

fn summary(execution: &Execution) -> String {
    match &execution.status {
        Ok(code) => format!("exit {code}"),
        Err(f) => format!("{:?}: {}", f.kind, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_diagnostics::{FileId, Span};
    use finch_interp::Site;
    use finch_mir::BlockId;

    fn completed() -> Execution {
        Execution {
            stdout: "hello 🐦\n".to_owned(),
            stderr: String::new(),
            status: Ok(0),
            marks: Default::default(),
            stats: Stats::default(),
            trace: vec![],
        }
    }

    fn failure(line: u32) -> Failure {
        Failure {
            kind: FailureKind::Trap,
            message: "precondition failed".to_owned(),
            stack: vec![Site {
                function: "main".to_owned(),
                block: BlockId::ENTRY,
                instruction: "assert".to_owned(),
                span: Span::from_offsets(FileId(0), line, line + 1),
            }],
        }
    }

    #[test]
    fn output_compares_bytes_and_reports_whole_characters() {
        let mut changed = completed();
        changed.stdout = "hello 🐧\n".into();
        let detail = difference(&completed(), &changed).unwrap_or_default();
        assert!(
            detail.contains("stdout at byte 9") && detail.contains("🐦") && detail.contains("🐧")
        );
        changed = completed();
        changed.stderr = "unexpected".into();
        let detail = difference(&completed(), &changed).unwrap_or_default();
        assert!(detail.contains("stderr at byte 0") && detail.contains("end of output"));
    }

    #[test]
    fn check_exit_codes_and_fault_sites_but_allow_different_execution_plans() {
        let mut a = completed();
        let mut b = completed();
        b.stats.cursor_allocations = 77;
        b.trace.push("another plan".into());
        assert_eq!(difference(&a, &b), None);
        b.status = Ok(1);
        assert!(difference(&a, &b).is_some());
        a.status = Err(failure(40));
        assert!(difference(&a, &b).is_some());
        b.status = Err(failure(41));
        assert!(difference(&a, &b).is_some());
        let mut same = failure(40);
        same.stack[0].function = "inlined".into();
        b.status = Err(same);
        assert_eq!(difference(&a, &b), None);
        assert!(!incomplete(&b));
        for kind in [FailureKind::Limit, FailureKind::Unsupported] {
            b.status = Err(Failure {
                kind,
                ..failure(40)
            });
            assert!(incomplete(&b));
            assert!(difference(&a, &b).is_some());
        }
    }
}
