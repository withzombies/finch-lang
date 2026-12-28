//! What the runtime is told about a closure environment.
use finch_diagnostics::Span;
use finch_mir::{FieldDef, MirBuilder};

use super::*;

const S: Span = Span::DUMMY;

fn class(module: &mut MirModule, kind: ClassKind, captures: Vec<MirType>) -> ClassId {
    let field = |(index, ty)| FieldDef::immutable(format!("cap{index}"), ty);
    let fields = captures.into_iter().enumerate().map(field).collect();
    module.add_class("Env", fields, false, false, false, false, kind, S)
}

#[test]
fn an_environment_is_shared_by_its_fields_and_is_no_class_to_the_runtime() {
    let mut module = MirModule::new("environments");
    let private = class(&mut module, ClassKind::User, vec![MirType::i64()]);
    let plain = class(&mut module, ClassKind::ClosureEnv, vec![MirType::i64()]);
    let holds = vec![MirType::String, MirType::Class(private)];
    let holds = class(&mut module, ClassKind::ClosureEnv, holds);

    let flags = |module: &MirModule, id: ClassId| {
        module
            .class_def(id)
            .map(|class| environment_flags(module, class))
    };
    // The class itself is never `Send`, and `ClassDef::type_flags` would
    // call it a class that stays with its task.
    assert_eq!(flags(&module, plain), Some(TypeFlags::SHAREABLE));
    assert_eq!(flags(&module, holds), Some(TypeFlags::empty()));

    module.classes[holds.index()].can_cycle = true;
    module.classes[holds.index()].reaches_cycle = true;
    let cyclic = TypeFlags::CAN_CYCLE | TypeFlags::REACHES_CYCLE;
    assert_eq!(flags(&module, holds), Some(cyclic));
}

/// Objects of separate builds are linked together, so an id never changes.
#[test]
fn a_type_id_is_the_same_in_every_build() {
    assert_eq!(stable_type_id("Node"), 0x66bd_1cc6_d2f6_b68d);
    assert_eq!(stable_type_id("geom.Point"), 0xea61_a16e_5870_f1c5);
}

#[test]
fn the_first_parameter_of_an_entry_names_its_environment() {
    let mut module = MirModule::new("environments");
    let receiver = class(&mut module, ClassKind::User, vec![MirType::i64()]);
    let env = class(&mut module, ClassKind::ClosureEnv, vec![MirType::i64()]);
    let mut function = |name: &str, params: Vec<MirType>| {
        let params = params.into_iter().map(|ty| (None, ty, S)).collect();
        let id = module.next_func_id();
        let mut b = MirBuilder::new_function(id, name, params, MirType::Void, S);
        b.ret(S);
        module.add_function(b.finish())
    };
    let entry = function("entry", vec![MirType::Class(env), MirType::i64()]);
    let method = function("method", vec![MirType::Class(receiver)]);
    let later = function("later", vec![MirType::i64(), MirType::Class(env)]);
    let free = function("free", vec![]);

    let found = |id: FuncId| {
        let function = module.function(id)?;
        environment_class(&module, function).map(|class| class.id)
    };
    assert_eq!(found(entry), Some(env));
    assert_eq!(found(method), None);
    assert_eq!(found(later), None);
    assert_eq!(found(free), None);
}
