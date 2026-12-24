//! Models of the search for unreachable actors in crates/finch-rt/src/arc/actors.rs, and
//! of designs that the RFC compares with it. Every variant that is broken on purpose must
//! fail. Every good one must hold in all executions and free the group in some of them.
//!
//! This checks the design and not the source. It covers relaxed, acquire and release
//! operations and leaves out sequential consistency. `--quick` skips the largest case.
mod machine;
mod pauses;
use machine::{Op, Order, Order::*, Regs, check};
use std::rc::Rc;

// The word: count in bits 0..32, version in 32..62, listed in 62, shared in 63.
const V: u64 = 1 << 32;
const LISTED: u64 = 1 << 62;
const SHARED: u64 = 1 << 63;
fn count(w: u64) -> u64 {
    w & 0xffff_ffff
}

#[derive(Clone, Copy)]
struct Cfg {
    first: Order,
    release: Order,
    version: bool,
    twice: bool,
    fence: bool,
    weak_lock: bool,
    weak_after: bool,
    one_word: bool,
    keep_lock: bool,
}
const GOOD: Cfg = Cfg {
    first: Acq,
    release: Rel,
    version: true,
    twice: true,
    fence: false,
    weak_lock: true,
    weak_after: true,
    one_word: true,
    keep_lock: true,
};

const OLD: usize = 11;
fn rmw(l: usize, o: Order, f: impl Fn(u64) -> Option<u64> + 'static) -> Op {
    Op::Rmw(l, o, OLD, Rc::new(move |w, _| f(w)))
}
fn swap(l: usize, o: Order, f: impl Fn(u64) -> Option<u64> + 'static) -> Op {
    Op::Swap(l, o, OLD, Rc::new(move |w, _| f(w)))
}
fn jump(f: impl Fn(&Regs) -> bool + 'static, by: usize) -> Op {
    Op::Jump(Rc::new(f), by)
}
fn lock(l: usize) -> Op {
    rmw(l, Acq, |w| (w == 0).then_some(1))
}
fn unlock(l: usize) -> Op {
    Op::Store(l, 0, Rel)
}
fn dec(c: Cfg, w: u64) -> u64 {
    assert!(count(w) > 0, "released a dead object");
    w - 1 + if c.version { V } else { 0 }
}
/// `o` is both the location of the count and the number of the object.
fn retain(o: usize) -> Vec<Op> {
    vec![Op::Use(o), rmw(o, Rlx, |w| Some(w + 1))]
}
fn release(c: Cfg, o: usize) -> Vec<Op> {
    vec![Op::Use(o), rmw(o, c.release, move |w| Some(dec(c, w)))]
}

/// Read all counts (registers from 0), do `between`, read again (from 4). Then run `then`
/// if nothing changed and all counts are explained by references inside the group.
fn last_check(
    c: Cfg,
    order: &[usize],
    inside: Rc<dyn Fn(&Regs, usize) -> u64>,
    between: Vec<Op>,
    then: Vec<Op>,
) -> Vec<Op> {
    let mut p: Vec<Op> = order.iter().map(|&o| Op::Load(o, o, c.first)).collect();
    p.extend(between);
    if c.twice {
        p.extend(order.iter().map(|&o| Op::Load(o, 4 + o, Rlx)));
    }
    let objs = order.to_vec();
    let mut then = then;
    if c.fence {
        then.insert(0, Op::Fence);
    }
    p.push(jump(
        move |r| {
            objs.iter().any(|&o| {
                count(r[o]) != inside(r, o) || (c.twice && (r[o] ^ r[4 + o]) & !LISTED != 0)
            })
        },
        then.len(),
    ));
    p.extend(then);
    p
}
fn one() -> Rc<dyn Fn(&Regs, usize) -> u64> {
    Rc::new(|_, _| 1)
}
fn rotations(n: usize) -> Vec<Vec<usize>> {
    (0..n)
        .map(|k| (0..n).map(|i| (i + k) % n).collect())
        .collect()
}
type Model = (Vec<u64>, usize, Vec<Vec<Op>>);

/// A ring of `n` objects. One task holds the first and moves on `turns` times.
fn walk(c: Cfg, n: usize, turns: usize) -> Vec<Model> {
    rotations(n)
        .into_iter()
        .map(|order| {
            let mut t = vec![];
            for i in 0..turns {
                t.push(Op::Use(i % n));
                t.extend(retain((i + 1) % n).split_off(1));
                t.extend(release(c, i % n));
            }
            t.extend(release(c, turns % n));
            let s = last_check(c, &order, one(), vec![], (0..n).map(Op::Free).collect());
            (
                (0..n)
                    .map(|i| SHARED | if i == 0 { 2 } else { 1 })
                    .collect(),
                n,
                vec![s, t],
            )
        })
        .collect()
}
/// As `walk` with two objects, and a second task that starts at the other one.
fn two_walks(c: Cfg, turns: usize) -> Vec<Model> {
    walk(c, 2, turns)
        .into_iter()
        .map(|(mut init, n, mut programs)| {
            init[1] += 1;
            let mut u = vec![];
            for i in 1..=turns {
                u.extend(retain((i + 1) % 2).split_off(1));
                u.extend(release(c, i % 2));
            }
            u.extend(release(c, (turns + 1) % 2));
            programs.push(u);
            (init, n, programs)
        })
        .collect()
}
const CLOSED: u64 = u64::MAX;
#[derive(Clone, Copy)]
struct Gate {
    parts: usize,
    closed_together: bool,
    close_all: bool,
    close: Order,
    leave: Order,
}
const PARTS: Gate = Gate {
    parts: 2,
    closed_together: true,
    close_all: true,
    close: Acq,
    leave: Rel,
};
/// The divided gate. Tasks walk as in `two_walks`, each through its own part of the
/// gate. The counts have no version and are read once. Locations: 0 and 1 the counts,
/// 2 and 3 the parts. With one part this is the gate of today.
fn gate(g: Gate, tasks: usize, turns: usize) -> Vec<Model> {
    let c = Cfg {
        version: false,
        twice: false,
        ..GOOD
    };
    rotations(2)
        .into_iter()
        .map(|order| {
            let programs = (0..tasks).map(|t| {
                let part = 2 + t % g.parts;
                let mut p = vec![];
                for i in t..t + turns {
                    p.extend([
                        Op::Use(i % 2),
                        rmw(part, Acq, |w| (w != CLOSED).then_some(w + 1)),
                        rmw((i + 1) % 2, Rlx, |w| Some(w + 1)),
                        rmw(part, g.leave, |w| Some(w - 1)),
                    ]);
                    p.extend(release(c, i % 2));
                }
                p.extend(release(c, (t + turns) % 2));
                p
            });
            // Close each part that is empty, as one compare and swap does. r7 counts them.
            let mut s = vec![];
            for k in 0..g.parts {
                if k > 0 && !g.close_all {
                    continue;
                }
                s.push(Op::Rmw(
                    2 + k,
                    g.close,
                    OLD,
                    Rc::new(|w, _| Some(if w == 0 { CLOSED } else { w })),
                ));
                s.push(Op::Set(Rc::new(move |r| {
                    if r[OLD] == 0 {
                        r[7] |= 1 << k
                    }
                })));
                if !g.closed_together {
                    s.extend([
                        jump(move |r| r[7] >> k & 1 == 0, 1),
                        Op::Store(2 + k, 0, Rel),
                    ]);
                }
            }
            let all = if g.close_all { (1 << g.parts) - 1 } else { 1 };
            let check = last_check(c, &order, one(), vec![], vec![Op::Free(0), Op::Free(1)]);
            s.push(jump(move |r| r[7] != all, check.len()));
            s.extend(check);
            if g.closed_together {
                for k in 0..g.parts {
                    s.extend([
                        jump(move |r| r[7] >> k & 1 == 0, 1),
                        Op::Store(2 + k, 0, Rel),
                    ]);
                }
            }
            let count =
                |o: u64| SHARED | (1 + (0..tasks as u64).filter(|t| t % 2 == o).count() as u64);
            (
                vec![count(0), count(1), 0, 0],
                2,
                std::iter::once(s).chain(programs).collect(),
            )
        })
        .collect()
}
/// One task takes B through A and hands that reference to a second task.
fn handoff(c: Cfg) -> Vec<Model> {
    rotations(2)
        .into_iter()
        .map(|order| {
            let mut t = vec![
                Op::Use(0),
                rmw(1, Rlx, |w| Some(w + 1)),
                Op::Store(2, 1, Rel),
            ];
            t.extend(release(c, 0));
            let mut u = vec![rmw(2, Acq, |w| (w == 1).then_some(2))];
            u.extend(retain(1));
            u.extend(release(c, 1));
            u.extend(release(c, 1));
            (
                vec![SHARED | 2, SHARED | 1, 0],
                2,
                vec![
                    last_check(c, &order, one(), vec![], vec![Op::Free(0), Op::Free(1)]),
                    t,
                    u,
                ],
            )
        })
        .collect()
}
/// A task stores a weak reference to A, drops its strong one and loads the weak one.
/// Locations: 2 registered in the weak table, 3 lock of the weak state, 4 dead.
fn weak(c: Cfg) -> Vec<Model> {
    rotations(2)
        .into_iter()
        .map(|order| {
            let mut t = vec![Op::Store(2, 1, Rlx)];
            t.extend(release(c, 0));
            t.extend([
                lock(3),
                Op::Load(4, 0, Rlx),
                jump(|r| r[0] == 1, 1),
                rmw(0, Acq, |w| Some(w + 1)),
                unlock(3),
                jump(|r| r[0] == 1, 3),
                Op::Use(0),
            ]);
            t.extend(release(c, 0));
            let hold = vec![
                Op::Load(2, 9, Rlx),
                jump(|r| r[9] == 0, 2),
                lock(3),
                Op::Set(Rc::new(|r| r[10] = 1)),
            ];
            // Without the early lock, mark it dead before freeing, as a final release does.
            let then = vec![
                jump(|r| r[10] == 1, 2),
                lock(3),
                Op::Set(Rc::new(|r| r[10] = 1)),
                Op::Store(4, 1, Rlx),
                Op::Free(0),
                Op::Free(1),
            ];
            let (before, between) = match (c.weak_lock, c.weak_after) {
                (false, _) => (vec![], vec![]),
                (_, true) => (vec![], hold),
                _ => (hold, vec![]),
            };
            let mut s = before;
            s.extend(last_check(c, &order, one(), between, then));
            s.extend([jump(|r| r[10] == 0, 1), unlock(3)]);
            (vec![SHARED | 2, SHARED | 1, 0, 0, 0], 2, vec![s, t])
        })
        .collect()
}
/// A task enters actor A, moves B out of its field and leaves. No count changes.
/// Locations: 2 lock of the turn, 3 whether A's field still refers to B.
fn turn(c: Cfg) -> Vec<Model> {
    rotations(2)
        .into_iter()
        .map(|order| {
            let mut t = vec![Op::Use(0), lock(2), rmw(3, Rlx, |_| Some(0)), unlock(2)];
            // Either keep B, or put it back in a second turn. Then let go.
            t.extend([
                Op::Either(5),
                Op::Use(1),
                lock(2),
                rmw(3, Rlx, |_| Some(1)),
                unlock(2),
                Op::Set(Rc::new(|r| r[8] = 1)),
            ]);
            t.extend(release(c, 0));
            t.push(jump(|r| r[8] == 1, 2));
            t.extend(release(c, 1));
            let mut s = vec![lock(2), Op::Load(3, 9, Rlx)];
            if !c.keep_lock {
                s.push(unlock(2));
            }
            s.extend(last_check(
                c,
                &order,
                Rc::new(|r, o| if o == 1 { r[9] } else { 1 }),
                vec![],
                vec![jump(|r| r[9] == 0, 2), Op::Free(0), Op::Free(1)],
            ));
            if c.keep_lock {
                s.push(unlock(2));
            }
            (vec![SHARED | 2, SHARED | 1, 0, 1], 2, vec![s, t])
        })
        .collect()
}
/// Two tasks drop the last outside references, to A and to B, during a search. Another
/// search follows when all is quiet. The group must be gone then.
/// Locations: 2 lock of the table, 3 its entries as bits, 4 and 5 marks apart from the words.
fn listing(c: Cfg) -> Vec<Model> {
    let mut out = vec![];
    for listed in 0..4u64 {
        let drop_one = |o: usize| {
            let bit = 1 << o;
            let mut t = vec![Op::Use(o)];
            if c.one_word {
                // A loop of compare and swap: listed already, or list it under the lock.
                t.extend([
                    Op::Either(5),
                    lock(2),
                    swap(o, c.release, move |w| {
                        (w & LISTED == 0 && count(w) > 1).then(|| dec(c, w) | LISTED)
                    }),
                    rmw(3, Rlx, move |w| Some(w | bit)),
                    unlock(2),
                    jump(|_| true, 1),
                    swap(o, c.release, move |w| {
                        (w & LISTED != 0 && count(w) > 1).then(|| dec(c, w))
                    }),
                ]);
            } else {
                t.extend([
                    rmw(4 + o, AcqRel, |_| Some(1)),
                    jump(|r| r[OLD] == 1, 3),
                    lock(2),
                    rmw(3, Rlx, move |w| Some(w | bit)),
                    unlock(2),
                    rmw(o, c.release, move |w| Some(dec(c, w))),
                ]);
            }
            t
        };
        let search = || {
            // Take the entries. Clear each mark and add a pin in one step. r8 is the set taken.
            let mut s = vec![lock(2), Op::Rmw(3, Rlx, 8, Rc::new(|_, _| Some(0)))];
            for o in 0..2 {
                let has = move |r: &Regs| r[8] >> o & 1 == 0;
                if c.one_word {
                    s.extend([jump(has, 1), rmw(o, Acq, |w| Some((w & !LISTED) + 1))]);
                } else {
                    s.extend([
                        jump(has, 2),
                        Op::Store(4 + o, 0, Rel),
                        rmw(o, Acq, |w| Some(w + 1)),
                    ]);
                }
            }
            s.push(unlock(2));
            s.extend(last_check(
                c,
                &[1, 0],
                Rc::new(|r, o| 1 + (r[8] >> o & 1)),
                vec![],
                vec![
                    jump(|r| r[8] == 0, 3),
                    Op::Free(0),
                    Op::Free(1),
                    Op::Set(Rc::new(|r| r[10] = 1)),
                ],
            ));
            // Remove the pins of a group that stays.
            for o in 0..2 {
                s.extend([
                    jump(move |r| r[10] == 1 || r[8] >> o & 1 == 0, 1),
                    rmw(o, c.release, move |w| Some(dec(c, w))),
                ]);
            }
            s
        };
        let mut s = search();
        s.push(Op::Join);
        let again = search();
        s.push(jump(|r| r[10] == 1, again.len()));
        s.extend(again);
        s.push(Op::Assert(
            "a dead group is on no list and would stay forever",
            Rc::new(|r| r[10] == 1),
        ));
        let word = |o: u64| SHARED | 2 | if listed >> o & 1 == 1 { LISTED } else { 0 };
        out.push((
            vec![word(0), word(1), 0, listed, listed & 1, listed >> 1],
            2,
            vec![s, drop_one(0), drop_one(1)],
        ));
    }
    out
}

fn main() {
    let v = |f: fn(&mut Cfg)| {
        let mut c = GOOD;
        f(&mut c);
        c
    };
    let mut wrong = 0;
    let mut run = |name: &str, good: bool, models: Vec<Model>| {
        let t = std::time::Instant::now();
        let (mut states, mut ends, mut freed, mut fault) = (0, 0, 0, None);
        for (init, objects, programs) in models {
            let r = check(&init, objects, &programs);
            states += r.states;
            ends += r.ends;
            freed += r.freed;
            if r.fault.is_some() {
                fault = r.fault;
                break;
            }
        }
        let ok = if good {
            fault.is_none() && freed > 0
        } else {
            fault.is_some()
        };
        wrong += usize::from(!ok);
        println!(
            "{} {name}: {states} states, {ends} ends, {freed} with a freed group, {:.1} s{}",
            if ok { "ok   " } else { "WRONG" },
            t.elapsed().as_secs_f32(),
            fault.map(|f| format!(". Fault: {f}")).unwrap_or_default()
        );
    };
    println!("The gate, with counts read once");
    run(
        "one part, as today, one task, 3 moves",
        true,
        gate(Gate { parts: 1, ..PARTS }, 1, 3),
    );
    run(
        "one part, as today, two tasks",
        true,
        gate(Gate { parts: 1, ..PARTS }, 2, 1),
    );
    run("two parts, one task, 3 moves", true, gate(PARTS, 1, 3));
    run("two parts, two tasks", true, gate(PARTS, 2, 1));
    println!("Versions instead of a gate");
    for turns in 1..=5 {
        run(
            &format!("two objects, {turns} moves"),
            true,
            walk(GOOD, 2, turns),
        );
    }
    run("three objects, 4 moves", true, walk(GOOD, 3, 4));
    run("two tasks, 2 moves each", true, two_walks(GOOD, 2));
    run("reference handed to another task", true, handoff(GOOD));
    run("weak load", true, weak(GOOD));
    run("turn that empties a field", true, turn(GOOD));
    run("suspects", true, listing(GOOD));
    println!("Deliberately broken");
    run(
        "gate: only one of two parts closed",
        false,
        gate(
            Gate {
                close_all: false,
                ..PARTS
            },
            2,
            1,
        ),
    );
    run(
        "gate: parts closed one after the other",
        false,
        gate(
            Gate {
                closed_together: false,
                ..PARTS
            },
            2,
            1,
        ),
    );
    run(
        "gate: closed without acquire",
        false,
        gate(
            Gate {
                close: Rlx,
                ..PARTS
            },
            1,
            2,
        ),
    );
    run(
        "gate: left without release",
        false,
        gate(
            Gate {
                leave: Rlx,
                ..PARTS
            },
            1,
            2,
        ),
    );
    run(
        "counts read once",
        false,
        walk(v(|c| c.twice = false), 2, 2),
    );
    run("no version", false, walk(v(|c| c.version = false), 2, 4));
    run(
        "first read relaxed",
        false,
        walk(
            v(|c| {
                c.first = Rlx;
                c.fence = true
            }),
            2,
            2,
        ),
    );
    run("release relaxed", false, walk(v(|c| c.release = Rlx), 2, 2));
    run(
        "weak state not locked before the second read",
        false,
        weak(v(|c| c.weak_lock = false)),
    );
    run(
        "weak state looked up before the first read",
        false,
        weak(v(|c| c.weak_after = false)),
    );
    run(
        "turns admitted after the fields were read",
        false,
        turn(v(|c| c.keep_lock = false)),
    );
    run(
        "mark apart from the count",
        false,
        listing(v(|c| c.one_word = false)),
    );
    use pauses::{
        CHECK, Check, LIST, List, READ, Read, deciding, member_list, reading, weak as weak_check,
    };
    println!("The search that gives way");
    run(
        "reading while an actor is called and dies",
        true,
        reading(READ),
    );
    run("comparing, one task, 3 moves", true, deciding(CHECK, 1, 3));
    run("comparing, two tasks, 1 move", true, deciding(CHECK, 2, 1));
    if !std::env::args().any(|arg| arg == "--quick") {
        run("comparing, two tasks, 2 moves", true, deciding(CHECK, 2, 2));
    }
    run("comparing, weak load", true, weak_check(CHECK));
    run(
        "list of members, a part for each task",
        true,
        member_list(LIST, true),
    );
    run(
        "list of members, one part for both tasks",
        true,
        member_list(LIST, false),
    );
    println!("Deliberately broken");
    run(
        "a call does not report",
        false,
        reading(Read {
            report_call: false,
            ..READ
        }),
    );
    run(
        "a dying actor does not report",
        false,
        reading(Read {
            report_death: false,
            ..READ
        }),
    );
    run(
        "reports read only before the first chunk",
        false,
        reading(Read {
            look_again: false,
            ..READ
        }),
    );
    run(
        "only the called actor is skipped, not what it leads to",
        false,
        reading(Read {
            spread: false,
            ..READ
        }),
    );
    run(
        "an actor with a turn is read",
        false,
        reading(Read {
            respect_turn: false,
            ..READ
        }),
    );
    run(
        "the search leaves the desk without release",
        false,
        reading(Read {
            close_releases: false,
            ..READ
        }),
    );
    run(
        "a list is announced without release",
        false,
        member_list(
            List {
                announce_releases: false,
                ..LIST
            },
            true,
        ),
    );
    run(
        "a list is freed without looking",
        false,
        member_list(
            List {
                look: false,
                ..LIST
            },
            true,
        ),
    );
    run(
        "the look does not acquire",
        false,
        member_list(
            List {
                look_acquires: false,
                ..LIST
            },
            true,
        ),
    );
    run(
        "a reader leaves without release",
        false,
        member_list(
            List {
                leave_releases: false,
                ..LIST
            },
            true,
        ),
    );
    run(
        "the look comes before the bit is gone",
        false,
        member_list(
            List {
                look_early: true,
                ..LIST
            },
            true,
        ),
    );
    run(
        "the next list does not wait for readers of the last",
        false,
        member_list(
            List {
                wait_for_old: false,
                ..LIST
            },
            true,
        ),
    );
    run(
        "parts are not drained",
        false,
        deciding(
            Check {
                drain: false,
                ..CHECK
            },
            2,
            2,
        ),
    );
    run(
        "a task does not report its reference",
        false,
        deciding(
            Check {
                report: false,
                ..CHECK
            },
            1,
            3,
        ),
    );
    run(
        "reports are ignored",
        false,
        deciding(
            Check {
                obey: false,
                ..CHECK
            },
            1,
            3,
        ),
    );
    run(
        "counts are read before the announcement",
        false,
        deciding(
            Check {
                count_early: true,
                ..CHECK
            },
            1,
            3,
        ),
    );
    run(
        "counts are read without acquire",
        false,
        deciding(
            Check {
                acquire: false,
                ..CHECK
            },
            1,
            3,
        ),
    );
    run(
        "counts are not compared",
        false,
        deciding(
            Check {
                count_last: false,
                ..CHECK
            },
            1,
            3,
        ),
    );
    run(
        "a weak load does not ask",
        false,
        weak_check(Check {
            ask: false,
            ..CHECK
        }),
    );
    if wrong > 0 {
        println!("{wrong} wrong");
        std::process::exit(1);
    }
}
