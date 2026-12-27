//! What a build reports and writes does not depend on the number of threads.
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::scope;

use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use super::super::report::Report;
use super::*;
use crate::{OptLevel, build_isa, host_target, isa::object_module};

/// Zero lets the builds of all tests share the cores.
const THREADS: [usize; 5] = [0, 1, 2, 3, 16];

/// How to spoil a function after its construction.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The verifier finds it.
    Result,
    /// Neither the verifier nor Cranelift expects it.
    Panic,
}

/// A chain of functions, each calling the one before. Every fifth is large, so
/// that its successors have to wait for its result.
fn build(threads: usize, faults: &[(usize, Fault)]) -> Result<Vec<u8>, CodegenError> {
    let isa = build_isa(host_target()?, OptLevel::Speed, false)?;
    let object = object_module("chain", Arc::clone(&isa))?;
    scope(|scope| {
        let workers = Workers::new(scope, NonZeroUsize::new(threads));
        let mut module = CodeModule::new(object, isa, workers, None);
        let mut signature = module.make_signature();
        signature.params.push(AbiParam::new(types::I64));
        signature.returns.push(AbiParam::new(types::I64));
        let mut before = None;
        for index in 0..60 {
            let symbol = format!("f{index}");
            let id = module.declare_function(&symbol, Linkage::Export, &signature)?;
            let mut ctx = module.make_context();
            ctx.func.signature = signature.clone();
            let mut builder = FunctionBuilderContext::new();
            let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
            let start = fb.create_block();
            fb.append_block_params_for_function_params(start);
            fb.switch_to_block(start);
            let mut value = fb.block_params(start)[0];
            let work = if index % 5 == 0 { 500 } else { 10 };
            for step in 0..work {
                let other = fb.ins().iadd_imm_s(value, step);
                value = fb.ins().imul(value, other);
            }
            if let Some(before) = before {
                let callee = module.declare_func_in_func(before, fb.func);
                let call = fb.ins().call(callee, &[value]);
                value = fb.inst_results(call)[0];
            }
            fb.ins().return_(&[value]);
            fb.seal_all_blocks();
            fb.finalize(module.target_config());
            let fault = faults.iter().find(|(at, _)| *at == index);
            match fault.map_or(Fault::None, |fault| fault.1) {
                Fault::None => {}
                Fault::Result => ctx.func.signature.returns.push(AbiParam::new(types::I32)),
                Fault::Panic => {
                    let name = cranelift_codegen::ir::ExternalName::testcase("absent");
                    for callee in ctx.func.dfg.ext_funcs.values_mut() {
                        callee.name = name.clone();
                    }
                }
            }
            module.define(Body {
                id,
                symbol,
                ctx,
                stop: None,
                measured: true,
                report: Report::None,
            })?;
            before = Some(id);
        }
        module.write_all()?;
        let product = module.into_file().object.finish();
        product
            .emit()
            .map_err(|e| CodegenError::Module(e.to_string()))
    })
}

#[test]
fn the_object_does_not_depend_on_the_number_of_threads() {
    let one = build(1, &[]).unwrap();
    for threads in THREADS {
        assert!(build(threads, &[]).unwrap() == one, "{threads} threads");
    }
}

#[test]
fn the_first_faulty_function_is_reported_with_any_number_of_threads() {
    // The first is large, so that the thread of the other is done before.
    let faults = [
        (25, Fault::Result),
        (26, Fault::Result),
        (59, Fault::Result),
    ];
    let one = build(1, &faults).unwrap_err().to_string();
    assert!(one.contains("f25"), "{one}");
    for threads in THREADS {
        for _ in 0..3 {
            assert_eq!(build(threads, &faults).unwrap_err().to_string(), one);
        }
    }
}

#[test]
fn a_panic_in_a_thread_reaches_the_caller_in_the_order_of_the_functions() {
    for threads in THREADS {
        let first = [(25, Fault::Result), (27, Fault::Panic)];
        assert!(
            build(threads, &first)
                .unwrap_err()
                .to_string()
                .contains("f25")
        );
        let first = [(25, Fault::Panic), (27, Fault::Result)];
        let result = catch_unwind(AssertUnwindSafe(|| build(threads, &first)));
        assert!(result.is_err(), "{threads} threads");
    }
}

#[test]
fn builds_at_the_same_time_have_the_same_result() {
    let one = build(1, &[]).unwrap();
    scope(|scope| {
        let builds = [(); 6].map(|()| scope.spawn(|| build(0, &[]).unwrap() == one));
        for build in builds {
            assert!(build.join().unwrap());
        }
    });
}
