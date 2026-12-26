//! Compile a program and find a function of it.

#![allow(clippy::expect_used, clippy::panic)]

use finch_mir::{
    Borrow, LocalId, LowerOptions, MirFunction, MirModule, Place, VerifyError, VerifyErrorKind,
    format_module, lower_typed_package, verify_module,
};
use finch_sema::check_source;

pub fn lower(source: &str, borrow: Borrow) -> MirModule {
    let checked = check_source("test.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let options = LowerOptions {
        borrow,
        ..LowerOptions::default()
    };
    lower_typed_package(&checked.package, &options)
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module()
}

/// The function with this name. A closure has the name of its function too.
pub fn function<'a>(module: &'a mut MirModule, name: &str) -> &'a mut MirFunction {
    let text = format_module(module);
    let wanted = format!("{name}$");
    let mut functions = module.functions.iter_mut();
    functions
        .find(|f| f.symbol == name || f.symbol.starts_with(&wanted))
        .unwrap_or_else(|| panic!("no `{name}` in\n{text}"))
}

pub fn part(local: u32, fields: &[usize]) -> Place {
    let place = Place::local(LocalId::new(local));
    fields.iter().fold(place, |place, &i| place.field(i))
}

/// The module is accepted as it is. After `change` the verifier has to say
/// that a value is missing, in a message with `reason`.
pub fn refused(mut module: MirModule, reason: &str, change: impl FnOnce(&mut MirModule)) {
    verify_module(&module).expect("the unchanged program is accepted");
    change(&mut module);
    let errors = verify_module(&module).expect_err("the broken program has to be refused");
    let missing = |e: &VerifyError| matches!(e.kind, VerifyErrorKind::ReadAfterTake { .. });
    let found = errors.iter().find(|e| missing(e));
    assert!(
        found.is_some_and(|e| e.kind.code() == "MIR018" && e.message.contains(reason)),
        "{:#?}\n{}",
        errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        format_module(&module)
    );
}
