//! Every change that the catalog offers in the whole library is a Finch program:
//! it passes the type checker and the checks after it, and its MIR verifies.

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_mir::{Borrow, LowerOptions, lower_typed_package};
use finch_mutate::{Kind, Selection, check_changed};
use finch_sema::{ImportGraph, SemaConfig, module_loader::load_directory_input};

fn modules() -> Vec<PathBuf> {
    let library = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    let mut modules: Vec<_> = fs::read_dir(library)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    modules.sort();
    assert!(modules.len() > 40);
    modules
}

/// The changes of one module, and the forms that were no program.
fn check(module: &PathBuf) -> (usize, Vec<String>) {
    let name = module.file_name().unwrap().to_str().unwrap();
    let input = load_directory_input(module, name).unwrap();
    let selection = Selection::of(Kind::all());
    let config = SemaConfig::default();
    let changed = check_changed(&input, config, ImportGraph::Tests, name, &selection);
    let diagnostics = &changed.sema.diagnostics;
    assert!(!diagnostics.has_errors(), "{name}: {diagnostics:?}");
    let count = changed.changes.len();
    let dropped = changed.dropped.iter().map(|dropped| {
        let change = &dropped.change;
        format!(
            "{}:{}: {} {} -> {}: {}",
            change.place.path.file_name().unwrap().display(),
            change.place.line,
            change.place.kind.name(),
            change.text,
            change.form,
            dropped.reason
        )
    });
    let dropped = dropped.collect();
    for optimize in [false, true] {
        let options = LowerOptions {
            debug_assertions: !optimize,
            optimize,
            borrow: Borrow::All,
            test_mode: true,
            count_rounds: true,
        };
        let lowered = lower_typed_package(&changed.sema.package, &options);
        assert!(lowered.is_ok(), "{name}: {:?}", lowered.err());
    }
    (count, dropped)
}

#[test]
fn every_change_of_the_library_is_a_program() {
    let modules = modules();
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let work = || {
        while let Some(module) = modules.get(next.fetch_add(1, Ordering::Relaxed)) {
            let start = std::time::Instant::now();
            let result = check(module);
            println!(
                "{} {:?} {} dropped {:#?}",
                module.file_name().unwrap().display(),
                start.elapsed(),
                result.0,
                result.1
            );
            results.lock().unwrap().push((module, result));
        }
    };
    let workers = std::thread::available_parallelism().map_or(4, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let worker = std::thread::Builder::new().stack_size(32 << 20);
            worker.spawn_scoped(scope, work).unwrap();
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort();
    let mut total = 0;
    let mut all_dropped = Vec::new();
    for (module, (count, dropped)) in results {
        println!(
            "{}: {count} changes, {} dropped",
            module.display(),
            dropped.len()
        );
        total += count;
        all_dropped.extend(dropped);
    }
    println!("{total} changes\n{}", all_dropped.join("\n"));
    assert!(total > 10_000);
}
