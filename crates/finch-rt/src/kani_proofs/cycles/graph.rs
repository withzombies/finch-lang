//! Each phase receives its actual inputs. Fixed graph shapes keep the
//! solver on the production branch under test. Native and Miri also run
//! complete collection on live client rings and dead self-references.
use super::{CycleColor, EMPTY, ObjHeader, Ordering, TypeDesc, ptr};
use crate::arc::cycles::Trial;
use crate::arc::retire::release_group;
use crate::kani_proofs::retire::{Probe, allocate, connect};
use finch_abi::VisitCallbackFn;

type Object = *mut ObjHeader;

#[repr(C)]
struct Ring {
    header: ObjHeader,
    fields: [Object; 2],
}

extern "C" fn visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: This visitor only receives a Ring's two initialized fields.
    let [first, second] = unsafe { *payload.cast::<[Object; 2]>() };
    callback(first, ctx);
    callback(second, ctx);
}

static DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_4359_4303,
    size: size_of::<Ring>(),
    visit_strong: Some(visit),
    ..EMPTY
};

fn node() -> Ring {
    Ring {
        header: ObjHeader::new_local(&DESC),
        fields: [ptr::null_mut(); 2],
    }
}

pub(super) fn trace_root(extra: bool) {
    let mut root = ObjHeader::new_local(&EMPTY);
    let count = 1 + usize::from(extra);
    root.count.store(count as isize, Ordering::Relaxed);
    root.set_cycle_color(CycleColor::Purple);
    let obj = &raw mut root;
    // SAFETY: This one local candidate has no fields or visitor.
    let trial = unsafe { Trial::trace(vec![obj]) };
    assert!(
        trial.nodes.len() == 1 && trial.nodes[0] == obj && root.cycle_color() == CycleColor::Gray,
        "queue one local root and mark it gray"
    );
    assert!(
        trial.counts.get(&obj.addr()) == Some(&count),
        "root registration consumes no physical edge"
    );
    assert!(trial.edges.get(&obj.addr()).is_some_and(Vec::is_empty));
    #[cfg(kani)]
    {
        kani::cover!(
            extra && trial.counts.get(&obj.addr()) == Some(&2),
            "root with two owners"
        );
        kani::cover!(
            !extra && trial.counts.get(&obj.addr()) == Some(&1),
            "root with one owner"
        );
    }
}

pub(super) fn trace(retained: bool) {
    let mut ring = node();
    let this = &raw mut ring;
    let obj = this.cast::<ObjHeader>();
    let external = usize::from(retained);
    // SAFETY: Exactly one field owns the enclosing allocation.
    // The task has exclusive access and the visitor reads only those fields.
    unsafe {
        (*this).fields = [obj, ptr::null_mut()];
        (*obj).count.store(1 + external as isize, Ordering::Relaxed);
        (*obj).set_cycle_color(CycleColor::Gray);
        let mut trial = Trial::new();
        trial.nodes = vec![obj];
        trial.counts.insert(obj.addr(), 1 + external);
        let mut work = Vec::new();
        trial.trace_fields(obj, &mut work);
        assert!(
            work.is_empty() && trial.nodes.len() == 1 && trial.nodes[0] == obj,
            "discover a repeated object once"
        );
        assert!(
            trial.counts.get(&obj.addr()) == Some(&external),
            "each physical self edge cancels a claim"
        );
        assert!(
            trial
                .edges
                .get(&obj.addr())
                .is_some_and(|e| e.len() == 1 && e[0] == obj),
            "preserve a physical edge and ignore the empty field"
        );
        assert!((*obj).cycle_color() == CycleColor::Gray);
        assert!(
            (*obj).strong_count(Ordering::Relaxed) == 1 + external,
            "trial deletion must not consume real references"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                retained && trial.counts.get(&obj.addr()) == Some(&1),
                "one external claim remains"
            );
            kani::cover!(
                !retained && trial.counts.get(&obj.addr()) == Some(&0),
                "the only claim was internal"
            );
        }
    }
}

pub(super) fn reachable(retained: bool) {
    let mut ring = node();
    let this = &raw mut ring;
    let obj = this.cast::<ObjHeader>();
    let clients = usize::from(retained);
    let mut trial = Trial::new();
    trial.nodes = vec![obj];
    trial.counts.insert(obj.addr(), clients);
    trial.edges.insert(obj.addr(), vec![obj]);
    // SAFETY: A gray self-ring with zero or one external claims.
    unsafe {
        (*this).fields[0] = obj;
        (*obj).count.store(1 + clients as isize, Ordering::Relaxed);
        (*obj).set_cycle_color(CycleColor::Gray);
        trial.mark_reachable();
    }
    let color = ring.header.cycle_color();
    assert!(
        color
            == if retained {
                CycleColor::Black
            } else {
                CycleColor::Gray
            },
        "protect only roots with outside claims"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            retained && color == CycleColor::Black,
            "keep the ring reachable"
        );
        kani::cover!(
            !retained && color == CycleColor::Gray,
            "leave a dead ring for classification"
        );
    }
}

pub(super) fn child(already_black: bool) {
    let mut target = ObjHeader::new_local(&EMPTY);
    if !already_black {
        target.set_cycle_color(CycleColor::Gray);
    }
    let child = &raw mut target;
    let mut work = Vec::new();
    let mut trial = Trial::new();
    trial.counts.insert(child.addr(), 0);
    // SAFETY: The indexed child outlives both visits from its live parent.
    unsafe {
        trial.protect_child(child, &mut work);
        trial.protect_child(child, &mut work);
    }
    assert!(
        target.cycle_color() == CycleColor::Black,
        "propagate reachability from the residual owner"
    );
    assert!(
        work.len() == usize::from(!already_black),
        "queue only newly protected descendants"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            already_black && work.is_empty(),
            "do not requeue a protected child"
        );
        kani::cover!(
            !already_black && work.len() == 1,
            "two fields discover one new child"
        );
    }
}

pub(super) fn last_owner() {
    let mut probe = Probe::new();
    // SAFETY: The member has one edge, to itself. There are no external
    // owners. All references and the observer survive until group teardown.
    unsafe {
        let obj = allocate(&raw mut probe, false);
        connect(obj, obj, ptr::null_mut(), 1);
        (*obj).set_cycle_color(CycleColor::Gray);
        let mut trial = Trial::new();
        trial.nodes = vec![obj];
        trial.counts.insert(obj.addr(), 0);
        trial.edges.insert(obj.addr(), vec![obj]);
        let group = trial.retire_unreachable();
        assert!(
            group.len() == 1,
            "retire a member with only internal claims"
        );
        assert!(
            (*obj).cycle_color() == CycleColor::White
                && (*obj).raw_count_word(Ordering::Acquire) == -2,
            "one internal claim must survive alongside the teardown pin"
        );
        #[cfg(kani)]
        kani::cover!(
            group.len() == 1 && (*obj).is_shared(Ordering::Acquire),
            "pin the white member"
        );
        release_group(group);
    }
    assert!(probe.destroyed == 1);
    probe.finish();
    #[cfg(kani)]
    kani::cover!(
        probe.destroyed == 1,
        "release its self edge after invalidation"
    );
}
