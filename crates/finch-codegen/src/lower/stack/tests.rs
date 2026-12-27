//! Compile real frames so changes in Cranelift's call-site or relocation
//! format cannot silently turn an unknown call into an unchecked leaf.
use super::*;
use crate::{OptLevel, SupportedTarget, build_object_module};

fn targets() -> Vec<SupportedTarget> {
    #[cfg(feature = "cross-compile")]
    return SupportedTarget::ALL.to_vec();
    #[cfg(not(feature = "cross-compile"))]
    vec![crate::host_target().unwrap()]
}

fn declare(module: &mut ObjectModule, name: &str) -> FuncId {
    module
        .declare_function(name, Linkage::Local, &module.make_signature())
        .unwrap()
}

fn define_calls(
    module: &mut ObjectModule,
    costs: &mut FrameCosts,
    id: FuncId,
    slot_bytes: u32,
    callees: &[FuncId],
) -> (FuncId, usize) {
    let mut ctx = module.make_context();
    let mut builder = FunctionBuilderContext::new();
    let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
    let start = fb.create_block();
    fb.switch_to_block(start);
    if slot_bytes > 0 {
        let slot = fb.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            slot_bytes,
            4,
        ));
        let value = fb.ins().iconst(PTR, 42);
        fb.ins().stack_store(PTR, value, slot, 0);
    }
    for &callee in callees {
        let callee = module.declare_func_in_func(callee, fb.func);
        fb.ins().call(callee, &[]);
    }
    fb.ins().return_(&[]);
    fb.seal_all_blocks();
    fb.finalize(module.target_config());
    let body = define(module, id, &mut ctx, costs).unwrap();
    (body, frame_size(&ctx).unwrap())
}

#[test]
fn bounded_call_trees_use_the_deepest_path_and_count_the_callers_own_frame() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut build_object_module("bounded", target, level, false).unwrap();
            let costs = &mut FrameCosts::default();
            let small = declare(m, "small");
            let large = declare(m, "large");
            let both = declare(m, "both");
            let parent = declare(m, "parent");
            let guarded = declare(m, "guarded");
            let (body, small_size) = define_calls(m, costs, small, 1024, &[]);
            assert_eq!(body, small);
            assert_eq!(costs.bounds[&small], small_size);
            let (body, large_size) = define_calls(m, costs, large, 4096, &[]);
            assert_eq!(body, large);
            assert!(large_size >= 4096);
            let (body, both_size) = define_calls(m, costs, both, 0, &[large, small, large]);
            assert_eq!(body, both, "{target:?} {level:?}");
            assert_eq!(costs.bounds[&both], both_size + large_size);
            let (body, parent_size) = define_calls(m, costs, parent, 128, &[both]);
            assert_eq!(body, parent);
            assert_eq!(costs.bounds[&parent], parent_size + both_size + large_size);
            let (body, _) = define_calls(m, costs, guarded, 4096, &[parent]);
            assert_ne!(body, guarded);
            assert!(!costs.bounds.contains_key(&guarded));
        }
    }
}

#[test]
fn recursive_unknown_indirect_and_oversized_calls_keep_a_checked_entry() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut build_object_module("checked", target, level, false).unwrap();
            let costs = &mut FrameCosts::default();
            let this = declare(m, "recursive");
            let first = declare(m, "first");
            let later = declare(m, "later");
            let large = declare(m, "large");
            assert_ne!(define_calls(m, costs, this, 0, &[this]).0, this);
            assert_ne!(define_calls(m, costs, first, 0, &[later]).0, first);
            assert_ne!(define_calls(m, costs, later, 0, &[first]).0, later);
            let bytes = STACK_ENTRY_RESERVE as u32;
            assert_ne!(define_calls(m, costs, large, bytes, &[]).0, large);

            let mut ctx = m.make_context();
            ctx.func.signature.params.push(AbiParam::new(PTR));
            let id = m
                .declare_function("dynamic", Linkage::Local, &ctx.func.signature)
                .unwrap();
            let mut builder = FunctionBuilderContext::new();
            let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
            let start = fb.create_block();
            fb.append_block_params_for_function_params(start);
            fb.switch_to_block(start);
            let target = fb.block_params(start)[0];
            let signature = fb.import_signature(m.make_signature());
            fb.ins().call_indirect(signature, target, &[]);
            fb.ins().return_(&[]);
            fb.seal_all_blocks();
            fb.finalize(m.target_config());
            assert_ne!(define(m, id, &mut ctx, costs).unwrap(), id);
            assert!(costs.bounds.is_empty());
        }
    }
}

/// The runtime's reserve holds the frames of a routine that never runs Finch
/// code. Any other routine could call back, and nothing would end that.
#[test]
fn only_runtime_routines_without_callbacks_are_called_without_a_check() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut build_object_module("leaves", target, level, false).unwrap();
            let costs = &mut FrameCosts::default();
            let import = |m: &mut ObjectModule, name| {
                m.declare_function(name, Linkage::Import, &m.make_signature())
                    .unwrap()
            };
            let [get, retain, release, own] = [
                symbols::RT_ARRAY_GET,
                symbols::RT_RC_INC,
                symbols::RT_RC_DEC_CYCLIC,
                "native",
            ]
            .map(|name| import(m, name));
            let small = declare(m, "small");
            let reads = declare(m, "reads");
            let (_, small_size) = define_calls(m, costs, small, 1024, &[]);
            let (body, size) = define_calls(m, costs, reads, 0, &[get, small, retain]);
            assert_eq!(body, reads, "{target:?} {level:?}");
            assert_eq!(costs.bounds[&reads], size + small_size);
            for (name, callees) in [
                ("releases", vec![get, release]),
                ("native_code", vec![own]),
                ("unknown", vec![get, declare(m, "later")]),
            ] {
                let id = declare(m, name);
                assert_ne!(define_calls(m, costs, id, 0, &callees).0, id, "{name}");
            }
            let large = declare(m, "large");
            let bytes = STACK_ENTRY_RESERVE as u32;
            assert_ne!(define_calls(m, costs, large, bytes, &[get]).0, large);
        }
    }
}

/// A trap report looks up the address after the call that grows the stack.
/// With a stop function the entry makes two more calls on its slow path.
#[test]
fn an_entry_that_can_stop_still_reports_the_call_that_grows() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut build_object_module("stops", target, level, false).unwrap();
            let costs = &mut FrameCosts::default();
            let plain = declare(m, "plain");
            let this = declare(m, "recursive");
            let stop = declare(m, "stop");
            costs.set_stop(this, stop);
            assert_ne!(define_calls(m, costs, plain, 0, &[plain]).0, plain);
            assert_ne!(define_calls(m, costs, this, 0, &[this]).0, this);
            let calls = |id| costs.entry_calls(id).expect("a checked entry");
            let (before, after) = (calls(plain).growth, calls(this).growth);
            assert_eq!(calls(this).all.len(), calls(plain).all.len() + 2);
            assert!(before.is_some(), "{target:?} {level:?}");
            assert!(after > before, "{target:?} {level:?}");
        }
    }
}
