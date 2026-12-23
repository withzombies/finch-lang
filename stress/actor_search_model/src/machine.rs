//! Tries every execution of a few small threads under C11 release/acquire and
//! relaxed atomics, by views. Each location keeps its history. A load may return
//! any value that is not older than what its thread has already seen. A read,
//! change and write in one step continues the history, and keeps what the earlier
//! release published (a release sequence). Left out: load buffering, where a relaxed
//! load sees a store that depends on it, and SeqCst. All writes append to the
//! history, which is exact here: each location is changed only by such combined
//! steps, by one thread, or under a lock.
use std::collections::HashSet;
use std::rc::Rc;

pub type Regs = [u64; 12];
type View = Vec<u8>;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    Rlx,
    Acq,
    Rel,
    AcqRel,
}
use Order::*;
impl Order {
    fn acq(self) -> bool {
        matches!(self, Acq | AcqRel)
    }
    fn rel(self) -> bool {
        matches!(self, Rel | AcqRel)
    }
}
#[derive(Clone)]
pub enum Op {
    Load(usize, usize, Order), // location, register
    /// Location, order, register for the old value. `None` waits.
    Rmw(usize, Order, usize, Rc<dyn Fn(u64, &Regs) -> Option<u64>>),
    /// The same as one branch of a compare and swap loop. `None` drops this execution,
    /// because another branch covers it.
    Swap(usize, Order, usize, Rc<dyn Fn(u64, &Regs) -> Option<u64>>),
    Store(usize, u64, Order),
    Fence,                                  // acquire
    Jump(Rc<dyn Fn(&Regs) -> bool>, usize), // forward by n if true
    Either(usize),                          // forward by n, or not
    Set(Rc<dyn Fn(&mut Regs)>),
    Use(usize), // read the fields of an object
    Free(usize),
    Join, // all other threads
    Assert(&'static str, Rc<dyn Fn(&Regs) -> bool>),
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct Msg {
    val: u64,
    view: View,
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct Thread {
    pc: usize,
    regs: Regs,
    view: View,
    pending: View,
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct State {
    mem: Vec<Vec<Msg>>,
    threads: Vec<Thread>,
    freed: Vec<bool>,
}

pub struct Report {
    pub states: usize,
    pub ends: usize,
    pub freed: usize,
    pub fault: Option<String>,
}

fn join(a: &mut View, b: &View) {
    for (x, y) in a.iter_mut().zip(b) {
        *x = (*x).max(*y);
    }
}

/// `init` gives the atomic locations. `objects` have fields that threads use and free.
pub fn check(init: &[u64], objects: usize, programs: &[Vec<Op>]) -> Report {
    let (locs, n) = (init.len(), programs.len());
    // One clock for each thread and object records unsynchronized reads of fields.
    let width = locs + n * objects;
    let zero = vec![0u8; width];
    let start = State {
        mem: init
            .iter()
            .map(|&val| {
                vec![Msg {
                    val,
                    view: zero.clone(),
                }]
            })
            .chain((0..n * objects).map(|_| {
                vec![Msg {
                    val: 0,
                    view: zero.clone(),
                }]
            }))
            .collect(),
        threads: vec![
            Thread {
                pc: 0,
                regs: [0; 12],
                view: zero.clone(),
                pending: zero.clone()
            };
            n
        ],
        freed: vec![false; objects],
    };
    let mut seen = HashSet::new();
    let mut work = vec![start];
    let mut rep = Report {
        states: 0,
        ends: 0,
        freed: 0,
        fault: None,
    };
    while let Some(s) = work.pop() {
        if !seen.insert(s.clone()) {
            continue;
        }
        rep.states += 1;
        let mut moved = false;
        for t in 0..n {
            let Some(op) = programs[t].get(s.threads[t].pc) else {
                continue;
            };
            let mut c = s.clone();
            c.threads[t].pc += 1;
            match op {
                Op::Load(l, r, o) => {
                    for ts in s.threads[t].view[*l] as usize..s.mem[*l].len() {
                        let mut c = c.clone();
                        let m = &s.mem[*l][ts];
                        let th = &mut c.threads[t];
                        th.view[*l] = ts as u8;
                        th.regs[*r] = m.val;
                        join(&mut th.pending, &m.view);
                        if o.acq() {
                            join(&mut th.view, &m.view);
                        }
                        work.push(c);
                    }
                    moved = true;
                    continue;
                }
                Op::Rmw(l, o, r, f) | Op::Swap(l, o, r, f) => {
                    let last = s.mem[*l].last().unwrap();
                    let Some(val) = f(last.val, &s.threads[t].regs) else {
                        moved |= matches!(op, Op::Swap(..));
                        continue;
                    };
                    let ts = s.mem[*l].len() as u8;
                    let th = &mut c.threads[t];
                    th.regs[*r] = last.val;
                    join(&mut th.pending, &last.view);
                    if o.acq() {
                        join(&mut th.view, &last.view);
                    }
                    th.view[*l] = ts;
                    let mut view = last.view.clone();
                    if o.rel() {
                        join(&mut view, &th.view);
                    }
                    view[*l] = ts;
                    c.mem[*l].push(Msg { val, view });
                }
                Op::Store(l, val, o) => {
                    let ts = s.mem[*l].len() as u8;
                    let th = &mut c.threads[t];
                    th.view[*l] = ts;
                    let mut view = if o.rel() {
                        th.view.clone()
                    } else {
                        zero.clone()
                    };
                    view[*l] = ts;
                    c.mem[*l].push(Msg { val: *val, view });
                }
                Op::Fence => {
                    let p = c.threads[t].pending.clone();
                    join(&mut c.threads[t].view, &p);
                }
                Op::Jump(f, by) => {
                    if f(&s.threads[t].regs) {
                        c.threads[t].pc += by
                    }
                }
                Op::Either(by) => {
                    let mut d = c.clone();
                    d.threads[t].pc += by;
                    work.push(d);
                }
                Op::Set(f) => f(&mut c.threads[t].regs),
                Op::Use(o) => {
                    if s.freed[*o] {
                        rep.fault = Some(format!("thread {t} uses object {o} after it was freed"));
                        return rep;
                    }
                    let l = locs + t * objects + o;
                    let ts = s.mem[l].len() as u8;
                    c.threads[t].view[l] = ts;
                    c.mem[l].push(Msg {
                        val: 0,
                        view: zero.clone(),
                    });
                }
                Op::Free(o) => {
                    if s.freed[*o] {
                        rep.fault = Some(format!("object {o} freed twice"));
                        return rep;
                    }
                    for u in (0..n).filter(|&u| u != t) {
                        let l = locs + u * objects + o;
                        if (s.threads[t].view[l] as usize) + 1 < s.mem[l].len() {
                            rep.fault = Some(format!(
                                "teardown of object {o} races with its use by thread {u}"
                            ));
                            return rep;
                        }
                    }
                    c.freed[*o] = true;
                }
                Op::Join => {
                    if (0..n).any(|u| u != t && s.threads[u].pc < programs[u].len()) {
                        continue;
                    }
                    for u in 0..n {
                        let v = s.threads[u].view.clone();
                        join(&mut c.threads[t].view, &v);
                    }
                }
                Op::Assert(why, f) => {
                    if !f(&s.threads[t].regs) {
                        rep.fault = Some((*why).into());
                        return rep;
                    }
                }
            }
            moved = true;
            work.push(c);
        }
        if !moved {
            if s.threads.iter().zip(programs).any(|(t, p)| t.pc < p.len()) {
                rep.fault = Some("deadlock".into());
                return rep;
            }
            rep.ends += 1;
            rep.freed += usize::from(s.freed.iter().any(|&f| f));
        }
    }
    rep
}
