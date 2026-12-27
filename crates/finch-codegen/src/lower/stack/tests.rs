//! Compile real frames so changes in Cranelift's call-site or relocation
//! format cannot silently turn an unknown call into an unchecked leaf.
use cranelift_module::Linkage;

use super::*;
use crate::layout::PTR_CLIF_TYPE as PTR;
use crate::lower::code_module::CodeModule;
use crate::{OptLevel, SupportedTarget};
use cranelift_codegen::ir::{AbiParam, InstBuilder, StackSlotData, StackSlotKind};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module};

fn targets() -> Vec<SupportedTarget> {
    #[cfg(feature = "cross-compile")]
    return SupportedTarget::ALL.to_vec();
    #[cfg(not(feature = "cross-compile"))]
    vec![crate::host_target().unwrap()]
}

fn declare(module: &mut CodeModule<'_>, name: &str) -> FuncId {
    module
        .declare_function(name, Linkage::Local, &module.make_signature())
        .unwrap()
}

fn define_calls(
    module: &mut CodeModule<'_>,
    id: FuncId,
    slot_bytes: u32,
    callees: &[FuncId],
) -> (bool, usize) {
    let ctx = calls(module, slot_bytes, callees);
    let (entry, frame) = compile(module, id, ctx, None);
    (entry.is_some(), frame)
}

/// A function that uses `slot_bytes` of its frame and calls each callee.
fn calls(module: &mut CodeModule<'_>, slot_bytes: u32, callees: &[FuncId]) -> Context {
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
    ctx
}

/// The checked entry of a function, if it needs one, and the size of its frame.
fn compile(
    module: &mut CodeModule<'_>,
    id: FuncId,
    ctx: Context,
    stop: Option<Stop>,
) -> (Option<EntryCalls>, usize) {
    let mut job = module.job(Body {
        id,
        symbol: id.to_string(),
        ctx,
        stop,
        measured: true,
        report: Report::None,
    });
    let isa = Arc::clone(&job.isa);
    let (compiled, entry) = job.compile(&*isa).unwrap();
    assert_eq!(compiled.checked.is_some(), entry.is_some());
    (entry, frame_size(&job.body.ctx).unwrap())
}

#[test]
fn bounded_call_trees_use_the_deepest_path_and_count_the_callers_own_frame() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut CodeModule::on_one_thread(target, level);
            let small = declare(m, "small");
            let large = declare(m, "large");
            let both = declare(m, "both");
            let parent = declare(m, "parent");
            let guarded = declare(m, "guarded");
            let (checked, small_size) = define_calls(m, small, 1024, &[]);
            assert!(!checked);
            assert_eq!(m.bound(small), Some(small_size));
            let (checked, large_size) = define_calls(m, large, 4096, &[]);
            assert!(!checked);
            assert!(large_size >= 4096);
            let (checked, both_size) = define_calls(m, both, 0, &[large, small, large]);
            assert!(!checked, "{target:?} {level:?}");
            assert_eq!(m.bound(both), Some(both_size + large_size));
            let (checked, parent_size) = define_calls(m, parent, 128, &[both]);
            assert!(!checked);
            assert_eq!(m.bound(parent), Some(parent_size + both_size + large_size));
            let (checked, _) = define_calls(m, guarded, 4096, &[parent]);
            assert!(checked);
            assert_eq!(m.bound(guarded), None);
        }
    }
}

#[test]
fn recursive_unknown_indirect_and_oversized_calls_keep_a_checked_entry() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut CodeModule::on_one_thread(target, level);
            let this = declare(m, "recursive");
            let first = declare(m, "first");
            let later = declare(m, "later");
            let large = declare(m, "large");
            assert!(define_calls(m, this, 0, &[this]).0);
            assert!(define_calls(m, first, 0, &[later]).0);
            assert!(define_calls(m, later, 0, &[first]).0);
            let bytes = STACK_ENTRY_RESERVE as u32;
            assert!(define_calls(m, large, bytes, &[]).0);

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
            assert!(compile(m, id, ctx, None).0.is_some());
            for id in [this, first, later, large, id] {
                assert_eq!(m.bound(id), None);
            }
        }
    }
}

/// The runtime's reserve holds the frames of a routine that never runs Finch
/// code. Any other routine could call back, and nothing would end that.
#[test]
fn only_runtime_routines_without_callbacks_are_called_without_a_check() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut CodeModule::on_one_thread(target, level);
            let import = |m: &mut CodeModule<'_>, name| {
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
            let (_, small_size) = define_calls(m, small, 1024, &[]);
            let (checked, size) = define_calls(m, reads, 0, &[get, small, retain]);
            assert!(!checked, "{target:?} {level:?}");
            assert_eq!(m.bound(reads), Some(size + small_size));
            for (name, callees) in [
                ("releases", vec![get, release]),
                ("native_code", vec![own]),
                ("unknown", vec![get, declare(m, "later")]),
            ] {
                let id = declare(m, name);
                assert!(define_calls(m, id, 0, &callees).0, "{name}");
            }
            let large = declare(m, "large");
            let bytes = STACK_ENTRY_RESERVE as u32;
            assert!(define_calls(m, large, bytes, &[get]).0);
        }
    }
}

/// A trap report looks up the address after the call that grows the stack.
/// With a stop function the entry makes two more calls on its slow path.
#[test]
fn an_entry_that_can_stop_still_reports_the_call_that_grows() {
    for target in targets() {
        for level in [OptLevel::None, OptLevel::Speed] {
            let m = &mut CodeModule::on_one_thread(target, level);
            let plain = declare(m, "plain");
            let this = declare(m, "recursive");
            let stop = declare(m, "stop");
            let stop = m.stop(stop);
            let ctx = calls(m, 0, &[plain]);
            let (plain, _) = compile(m, plain, ctx, None);
            let ctx = calls(m, 0, &[this]);
            let (this, _) = compile(m, this, ctx, Some(stop));
            let (plain, this) = (plain.expect("checked"), this.expect("checked"));
            let (before, after) = (plain.growth, this.growth);
            assert_eq!(this.all.len(), plain.all.len() + 2);
            assert!(before.is_some(), "{target:?} {level:?}");
            assert!(after > before, "{target:?} {level:?}");
        }
    }
}
