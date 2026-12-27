//! Exercise boundaries even when source isolation already rejects a use.
use super::*;
use finch_abi::symbols;
use finch_mir::{FieldDef, HandoffMeta, MirBuilder, Span, Statement, verify_module};

const S: Span = Span::DUMMY;

/// Build a single candidate and forward it through a local alias to a
/// known helper. Tests change one property of this graph at a time. The
/// module is one that native code accepts: the closure lends its environment
/// to the entry, which reads it and leaves the count alone.
fn candidate() -> (MirModule, FuncId, LocalId) {
    let mut module = MirModule::new("frames");
    module.lends_receivers = true;
    let cell = module.add_class(
        "MutableBox",
        vec![FieldDef::mutable("value", MirType::i64())],
        false,
        false,
        false,
        false,
        ClassKind::ClosureEnv,
        S,
    );
    let env = module.add_class(
        "Environment",
        vec![FieldDef::immutable("count", MirType::Class(cell))],
        false,
        false,
        false,
        false,
        ClassKind::ClosureEnv,
        S,
    );
    let callback = MirType::Closure {
        params: vec![],
        ret: Box::new(MirType::Void),
        is_send: false,
    };
    let mut sink = |name: &str, ty: MirType, lent: bool| {
        let mut b = MirBuilder::new_function(
            module.next_func_id(),
            name,
            vec![(None, ty, S)],
            MirType::Void,
            S,
        );
        let param = b.func().params[0];
        if lent {
            b.func_mut().is_cancellable = true;
            b.func_mut().locals[param.index()].is_borrowed = true;
        } else {
            b.rc_dec(param, false, S);
        }
        b.assign(LocalId::RETURN_PLACE, Rvalue::Use(Operand::const_void()), S);
        b.ret(S);
        module.add_function(b.finish())
    };
    let func = sink("callback", MirType::Class(env), true);
    let helper = sink("helper", callback.clone(), false);
    let mut b = MirBuilder::new_function(module.next_func_id(), "owner", vec![], MirType::Void, S);
    let count = b.new_temp(MirType::Class(cell), None, S);
    let work = b.new_temp(callback.clone(), None, S);
    let alias = b.new_temp(callback, None, S);
    b.assign(
        count,
        Rvalue::AllocClass {
            class_id: cell,
            fields: vec![Operand::const_i64(0)],
        },
        S,
    );
    b.assign(
        work,
        Rvalue::AllocClosure {
            func,
            captures: vec![Operand::move_local(count)],
        },
        S,
    );
    b.assign(alias, Rvalue::Use(Operand::move_local(work)), S);
    let done = b.new_block();
    b.call(
        MirCallee::Direct(helper),
        vec![Operand::move_local(alias)],
        None,
        done,
        None,
        None,
        false,
        S,
    );
    b.switch_to_block(done);
    b.assign(LocalId::RETURN_PLACE, Rvalue::Use(Operand::const_void()), S);
    b.ret(S);
    let owner = module.add_function(b.finish());
    assert_eq!(verify_module(&module), Ok(()));
    assert_eq!(FrameCaptures::infer(&module).0.len(), 2);
    (module, owner, alias)
}

#[test]
fn foreign_calls_and_publication_disqualify_the_entire_group() {
    let (module, owner, alias) = candidate();
    for kind in [
        StatementKind::MakeShared(Place::local(alias)),
        StatementKind::MakeSharedLeaves(Place::local(alias)),
    ] {
        let mut m = module.clone();
        m.functions[owner.index()].blocks[0]
            .statements
            .push(Statement::dummy(kind));
        assert!(FrameCaptures::infer(&m).0.is_empty());
    }
    for boundary in [
        Some(MirCallee::foreign("callback_adapter")),
        Some(MirCallee::runtime(symbols::RT_SCOPE_SPAWN)),
        None,
    ] {
        let mut m = module.clone();
        let block = &mut m.functions[owner.index()].blocks[0];
        if let Some(TerminatorKind::Call {
            callee, handoff, ..
        }) = block.terminator.as_mut().map(|term| &mut term.kind)
        {
            if let Some(other) = boundary {
                *callee = other;
            } else {
                *handoff = Some(Box::new(HandoffMeta::transfer(0)));
            }
        }
        assert!(FrameCaptures::infer(&m).0.is_empty());
    }
}

#[test]
fn compiler_identity_and_acyclic_ownership_are_required() {
    let (module, _, _) = candidate();
    for edit in [
        |c: &mut ClassDef| c.kind = ClassKind::User,
        |c: &mut ClassDef| c.has_drop = true,
        |c: &mut ClassDef| c.fields[0].is_weak = true,
        |c: &mut ClassDef| c.can_cycle = true,
        |c: &mut ClassDef| c.reaches_cycle = true,
        |c: &mut ClassDef| c.is_send = true,
    ] {
        for index in 0..module.classes.len() {
            let mut m = module.clone();
            edit(&mut m.classes[index]);
            assert!(FrameCaptures::infer(&m).0.is_empty());
        }
    }
}

#[test]
fn extra_frame_storage_is_bounded() {
    // One mutable value and one reference to it, each with its own header
    // and the word for the address of the code.
    let fixed = 2 * (OBJ_HEADER_SIZE + PTR_SIZE + CODE_WORD);
    let limit = (MAX_CAPTURE_BYTES_PER_FRAME - fixed) / PTR_SIZE;
    let (module, owner, _) = candidate();
    for extra in [limit, limit + 1] {
        let mut m = module.clone();
        for i in 0..extra {
            m.classes[1]
                .fields
                .push(FieldDef::immutable(format!("n{i}"), MirType::i64()));
        }
        for stmt in &mut m.functions[owner.index()].blocks[0].statements {
            if let StatementKind::Assign {
                value: Rvalue::AllocClosure { captures, .. },
                ..
            } = &mut stmt.kind
            {
                captures.resize(1 + extra, Operand::const_i64(0));
            }
        }
        assert_eq!(verify_module(&m), Ok(()));
        assert_eq!(
            FrameCaptures::infer(&m).0.len(),
            if extra == limit { 2 } else { 0 }
        );
    }
}
