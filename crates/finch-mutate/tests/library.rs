//! Every change that the catalog offers in the whole library is a Finch program:
//! it passes the type checker and the checks after it, and its MIR verifies.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_mir::{Borrow, LowerOptions, lower_typed_package};
use finch_mutate::{Kind, Scope, Selection, check_changed};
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
fn check(module: &Path) -> (usize, Vec<String>) {
    let name = module.file_name().unwrap().to_str().unwrap();
    let input = load_directory_input(module, name).unwrap();
    let selection = Selection::of(Kind::all());
    let config = SemaConfig::default();
    let scope = Scope {
        package: name.to_owned(),
        within: None,
        lines: None,
    };
    let changed = check_changed(&input, config, ImportGraph::Tests, &scope, &selection);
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
    // An unoptimized compiler needs minutes for the second one.
    let both: &[bool] = if cfg!(debug_assertions) {
        &[false]
    } else {
        &[false, true]
    };
    for &optimize in both {
        let options = LowerOptions {
            debug_assertions: !optimize,
            optimize,
            borrow: Borrow::All,
            test_mode: true,
            holds_changes: true,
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
            let result = check(module);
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
    let results = results.into_inner().unwrap();
    let total: usize = results.iter().map(|(_, (count, _))| count).sum();
    println!("{total} changes in {} modules", results.len());
    assert!(total > 10_000);
    let dropped = results.into_iter().flat_map(|(_, (_, dropped))| dropped);
    assert_eq!(dropped.collect::<Vec<_>>(), [""; 0]);
}
