use finch_diagnostics::Span;

use super::*;
use crate::builder::MirBuilder;
use crate::ir::Place;

const SPAN: Span = Span::DUMMY;

fn callback() -> MirType {
    MirType::FnPtr {
        params: Vec::new(),
        ret: Box::new(MirType::Void),
    }
}

/// A function with one callback parameter that makes the given calls.
fn function(id: u32, calls: Vec<MirCallee>) -> MirFunction {
    let params = vec![(None, callback(), SPAN)];
    let name = format!("f{id}");
    let mut b = MirBuilder::new_function(FuncId::new(id), &name, params, MirType::Void, SPAN);
    for callee in calls {
        let args = match callee {
            MirCallee::Direct(_) => vec![Operand::copy_local(LocalId::new(1))],
            _ => Vec::new(),
        };
        b.call_finch(callee, args, None, None, SPAN);
    }
    b.ret(SPAN);
    b.finish()
}

fn direct(id: u32) -> MirCallee {
    MirCallee::Direct(FuncId::new(id))
}

fn stops(functions: Vec<MirFunction>) -> (MirModule, Vec<usize>) {
    let mut module = MirModule::new("recursion");
    module.functions = functions;
    let before = module.functions.len();
    let added = run_recursion_stops(&mut module);
    assert_eq!(module.functions.len(), before + added);
    let marked = |f: &&MirFunction| f.stop.is_some();
    let found = module.functions.iter().filter(marked);
    let found = found.map(|f| f.id.index()).collect();
    (module, found)
}

#[test]
fn only_members_of_a_cycle_can_stop_at_their_start() {
    // 0 calls the pair 1 and 2 and the leaf 3. 4 calls itself.
    let (module, found) = stops(vec![
        function(0, vec![direct(1), direct(3)]),
        function(1, vec![direct(2)]),
        function(2, vec![direct(3), direct(1)]),
        function(3, vec![]),
        function(4, vec![direct(4)]),
    ]);
    assert_eq!(found, [1, 2, 4]);
    let stop = module.function(module.functions[1].stop.unwrap()).unwrap();
    assert_eq!(stop.symbol, "f1$stop");
    assert_eq!(stop.params.len(), 1);
    assert!(matches!(
        stop.blocks[0].terminator.as_ref().unwrap().kind,
        TerminatorKind::PropagateCancel
    ));
}

#[test]
fn a_callback_closes_a_cycle_only_with_a_function_of_its_type() {
    let own = MirCallee::FnPtr(Place::local(LocalId::new(1)));
    let (_, found) = stops(vec![function(0, vec![own.clone()])]);
    assert_eq!(found, [0_usize; 0], "nothing here has that type");

    // 0 runs its callback. 1 creates a closure over 2, which calls 0 again.
    let mut b = MirBuilder::new(function(1, vec![]));
    b.func_mut().blocks[0].terminator = None;
    b.switch_to_block(BlockId::ENTRY);
    let closure = b.new_temp(callback(), None, SPAN);
    let value = Rvalue::AllocClosure {
        func: FuncId::new(2),
        captures: Vec::new(),
    };
    b.assign(Place::local(closure), value, SPAN);
    b.ret(SPAN);
    let (_, found) = stops(vec![
        function(0, vec![own]),
        b.finish(),
        function(2, vec![direct(0)]),
    ]);
    assert_eq!(found, [0, 2]);
}

#[test]
fn cleanup_and_the_process_entry_run_to_their_end() {
    let mut cleanup = function(0, vec![direct(0)]);
    cleanup.is_exit_action = true;
    let mut callback = function(1, vec![direct(1)]);
    callback.is_cancellable = false;
    let mut module = MirModule::new("entry");
    module.functions = vec![cleanup, callback, function(2, vec![direct(2)])];
    module.entry_fn = Some(FuncId::new(2));
    assert_eq!(run_recursion_stops(&mut module), 0);
}
