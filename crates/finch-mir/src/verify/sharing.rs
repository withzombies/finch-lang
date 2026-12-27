//! Whether a type that says it is `Send` holds only what several tasks may
//! use at once.
//!
//! Codegen copies this mark into the descriptor of a class, and the runtime
//! trusts it when a task publishes an object. With a wrong mark a private
//! object stays behind a shared one with a count that is not atomic, and two
//! tasks change it.

use super::Reporter;
use crate::ir::{BlockId, ClassKind, FieldDef, MirModule, MirType};
use crate::pretty::format_type;

/// Compare the mark of every struct, enum and class with its fields. A handle
/// of the runtime or of a Rust binding has no fields here.
pub(super) fn check(module: &MirModule, report: &mut Reporter<'_>) {
    let private = |ty: &MirType| !ty.is_send(module);
    let mut marks = Vec::new();
    for def in module.structs.iter().filter(|def| def.is_send) {
        let field = def.fields.iter().find(|field| private(&field.ty));
        marks.push((&def.name, def.span, field.map(|field| &field.ty)));
    }
    for def in module.enums.iter().filter(|def| def.is_send) {
        let mut parts = def.variants.iter().flat_map(|variant| &variant.fields);
        marks.push((&def.name, def.span, parts.find(|ty| private(ty))));
    }
    for def in module.classes.iter().filter(|def| def.is_send) {
        // Who holds the lock of a mutex has its value alone. The fields of
        // any other object are open to everybody who can reach it.
        let changes = |field: &FieldDef| {
            def.kind != ClassKind::MutexStorage && (field.is_mutable || field.is_weak)
        };
        // Only the turn of an actor reads its fields.
        let mut fields = def.fields.iter().filter(|_| def.kind != ClassKind::Actor);
        let field = fields.find(|field| private(&field.ty) || changes(field));
        marks.push((&def.name, def.span, field.map(|field| &field.ty)));
    }
    for (name, span, field) in marks {
        if let Some(ty) = field {
            report.at(BlockId::ENTRY, None, span);
            report.invalid(format!(
                "`{name}` is marked as `Send`, but a task can change its field of type `{}`",
                format_type(module, ty)
            ));
        }
    }
}
