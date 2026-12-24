//! The search that gives way: notes on idle actors, reading in chunks, and a last
//! comparison during which tasks report the references that they take.
use crate::machine::{Op, Order::*, Regs};
use crate::{Model, OLD, SHARED, count, jump, lock, rmw, unlock};
use std::rc::Rc;

fn set(f: impl Fn(&mut Regs) + 'static) -> Op {
    Op::Set(Rc::new(f))
}
/// `body` runs only if `f` holds.
fn when(f: impl Fn(&Regs) -> bool + 'static, body: Vec<Op>) -> Vec<Op> {
    let mut p = vec![jump(move |r| !f(r), body.len())];
    p.extend(body);
    p
}
fn cat(parts: Vec<Vec<Op>>) -> Vec<Op> {
    parts.into_iter().flatten().collect()
}

#[derive(Clone, Copy)]
pub struct Read {
    pub report_call: bool,
    pub report_death: bool,
    pub look_again: bool,
    pub spread: bool,
    pub respect_turn: bool,
    pub close_releases: bool,
}
pub const READ: Read = Read {
    report_call: true,
    report_death: true,
    look_again: true,
    spread: true,
    respect_turn: true,
    close_releases: true,
};

/// Actor A refers to B in a field, and B refers to A. A task calls A, changes the field
/// (which frees B), leaves, and drops A, which frees A.
///
/// The search copies A from the table of actors and asks to hear of its death. It asks to
/// hear of a call only when it reads A, and then under the desk and the owner table.
///
/// Locations: 0 and 1 counts, 2 lock of the owner table, 3 a call must report, 4 the desk,
/// 5 A was reported, 6 A has a turn, 7 A is registered, 8 lock of the table of actors,
/// 9 the field of A leads to B, 10 the death must be reported, 11 the desk is open. Notes stay
/// after the search. Who takes one away then does not go to the desk.
pub fn reading(c: Read) -> Vec<Model> {
    let (table, watched, desk, reported, busy, reg, actors, death) = (2, 3, 4, 5, 6, 7, 8, 10);
    let open = 11;
    // Registers: 0 A was copied, 7 A may be read, 8 stop reading.
    let mut s = vec![Op::Store(open, 1, Rlx), lock(actors), Op::Load(reg, 0, Rlx)];
    s.extend(when(|r| r[0] == 1, vec![Op::Store(death, 1, Rlx)]));
    s.push(unlock(actors));
    let look = || {
        vec![
            Op::Load(reported, 2, Rlx),
            set(|r| {
                if r[2] == 1 {
                    r[8] = 1
                }
            }),
        ]
    };
    // r3: the field still leads to B. Object 2 is its old value, which the task overwrites.
    let respect = c.respect_turn;
    let first = cat(vec![
        vec![lock(desk)],
        look(),
        when(
            |r| r[8] == 0,
            cat(vec![
                vec![lock(table), Op::Load(busy, 1, Rlx)],
                when(
                    move |r| r[1] == 0 || !respect,
                    vec![Op::Store(watched, 1, Rlx), set(|r| r[7] = 1)],
                ),
                vec![unlock(table)],
                when(
                    |r| r[7] == 1,
                    cat(vec![
                        vec![Op::Use(0), Op::Load(9, 3, Rlx)],
                        when(|r| r[3] == 1, vec![Op::Use(2)]),
                    ]),
                ),
            ]),
        ),
        vec![unlock(desk)],
    ]);
    // After a report, `spread` stops using what A leads to. Without it, only A is skipped.
    let spread = c.spread;
    let second = cat(vec![
        vec![lock(desk)],
        if c.look_again { look() } else { vec![] },
        when(
            move |r| (r[8] == 0 || !spread) && r[7] == 1 && r[3] == 1,
            vec![Op::Use(1)],
        ),
        vec![unlock(desk)],
    ]);
    s.extend(when(|r| r[0] == 1, cat(vec![first, second])));
    s.push(Op::Store(open, 0, if c.close_releases { Rel } else { Rlx }));

    // Take the note away under the lock that protects it, and report after that.
    let leave_note = |lock_at: usize, note: usize, change: Op, reports: bool| {
        let mut p = vec![
            lock(lock_at),
            rmw(note, Rlx, |_| Some(0)),
            set(|r| r[6] = r[OLD]),
            change,
            unlock(lock_at),
        ];
        if reports {
            p.extend(when(
                |r| r[6] == 1,
                cat(vec![
                    vec![Op::Load(open, 5, Acq)],
                    when(
                        |r| r[5] == 1,
                        vec![lock(desk), Op::Store(reported, 1, Rlx), unlock(desk)],
                    ),
                ]),
            ));
        }
        p
    };
    let t = cat(vec![
        leave_note(table, watched, Op::Store(busy, 1, Rlx), c.report_call),
        vec![Op::Use(0), Op::Free(2), Op::Store(9, 0, Rlx)],
        // Release B. Its last release frees it and the reference that it holds to A.
        vec![
            rmw(1, Rel, |w| Some(w - 1)),
            Op::Fence,
            Op::Use(1),
            Op::Free(1),
            rmw(0, Rel, |w| Some(w - 1)),
        ],
        vec![lock(table), Op::Store(busy, 0, Rlx), unlock(table)],
        vec![Op::Use(0), rmw(0, Rel, |w| Some(w - 1)), Op::Fence],
        leave_note(actors, death, Op::Store(reg, 0, Rlx), c.report_death),
        vec![Op::Free(0)],
    ]);
    vec![(
        vec![SHARED | 2, SHARED | 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0],
        3,
        vec![s, t],
    )]
}

#[derive(Clone, Copy)]
pub struct Check {
    pub drain: bool,
    pub report: bool,
    pub obey: bool,
    pub count_last: bool,
    pub count_early: bool,
    pub ask: bool,
    pub acquire: bool,
}
pub const CHECK: Check = Check {
    drain: true,
    report: true,
    obey: true,
    count_last: true,
    count_early: false,
    ask: true,
    acquire: true,
};
const CLOSED: u64 = 1 << 40;
const CHECKING: u64 = 1 << 41;
const INFLIGHT: u64 = (1 << 40) - 1;
const PART: usize = 2;
const DESK: usize = 4;
const TOUCHED: usize = 5;
const DEAD: usize = 6;

/// Announce the comparison to one part after the other, read each count once, then decide
/// at the desk. No two parts are ever closed together.
fn decide(c: Check, order: &[usize]) -> Vec<Op> {
    let counts = || {
        order
            .iter()
            .map(|&o| Op::Load(o, o, if c.acquire { Acq } else { Rlx }))
            .collect::<Vec<_>>()
    };
    let mut s = vec![];
    if c.count_early {
        s.extend(counts());
    }
    for p in PART..PART + 2 {
        if c.drain {
            s.extend([
                rmw(p, Acq, |w| Some(w | CLOSED)),
                rmw(p, Acq, |w| (w & INFLIGHT == 0).then_some(CHECKING)),
            ]);
        } else {
            s.push(rmw(p, Acq, |w| Some(w | CHECKING)));
        }
    }
    if !c.count_early {
        s.extend(counts());
    }
    s.extend([lock(DESK), Op::Load(TOUCHED, 4, Rlx)]);
    let (n, obey, cl) = (order.len(), c.obey, c.count_last);
    let ok = move |r: &Regs| (r[4] == 0 || !obey) && (!cl || (0..n).all(|o| count(r[o]) == 1));
    s.extend(when(ok, vec![Op::Store(DEAD, 1, Rlx), set(|r| r[10] = 1)]));
    s.push(unlock(DESK));
    s.extend(when(|r| r[10] == 1, (0..n).map(Op::Free).collect()));
    s
}
fn enter(part: usize) -> Vec<Op> {
    vec![
        rmw(part, Acq, |w| (w & CLOSED == 0).then_some(w + 1)),
        set(|r| r[9] = r[OLD]),
    ]
}
fn leave(part: usize) -> Op {
    rmw(part, Rel, |w| Some(w - 1))
}
fn take(c: Check, part: usize, o: usize) -> Vec<Op> {
    let mut p = enter(part);
    p.push(rmw(o, Rlx, |w| Some(w + 1)));
    if c.report {
        p.extend(when(
            |r| r[9] & CHECKING != 0,
            vec![
                lock(DESK),
                rmw(TOUCHED, Rlx, move |w| Some(w | 1 << o)),
                unlock(DESK),
            ],
        ));
    }
    p.push(leave(part));
    p
}
fn drop_one(o: usize) -> Vec<Op> {
    vec![Op::Use(o), rmw(o, Rel, |w| Some(w - 1))]
}

/// Tasks move around a ring of shared objects without a turn, each through its own part.
pub fn deciding(c: Check, tasks: usize, turns: usize) -> Vec<Model> {
    [[0, 1], [1, 0]]
        .iter()
        .map(|order| {
            let walks = (0..tasks).map(|t| {
                let mut p = vec![];
                for i in t..t + turns {
                    p.push(Op::Use(i % 2));
                    p.extend(take(c, PART + t % 2, (i + 1) % 2));
                    p.extend(drop_one(i % 2));
                }
                p.extend(drop_one((t + turns) % 2));
                p
            });
            let n = |o: u64| SHARED | (1 + (0..tasks as u64).filter(|t| t % 2 == o).count() as u64);
            (
                vec![n(0), n(1), 0, 0, 0, 0, 0],
                2,
                std::iter::once(decide(c, order)).chain(walks).collect(),
            )
        })
        .collect()
}
/// A task has a strong and a weak reference to A. It drops the strong one and loads the
/// weak one, moves to B through it, and lets go.
pub fn weak(c: Check) -> Vec<Model> {
    [[0, 1], [1, 0]]
        .iter()
        .map(|order| {
            let up = || vec![Op::Use(0), rmw(0, Rlx, |w| Some(w + 1)), set(|r| r[7] = 1)];
            let mut asked = vec![lock(DESK), Op::Load(DEAD, 5, Rlx)];
            let ask = c.ask;
            asked.extend(when(
                move |r| r[5] == 0 || !ask,
                cat(vec![up(), vec![rmw(TOUCHED, Rlx, |w| Some(w | 1))]]),
            ));
            asked.push(unlock(DESK));
            let mut t = cat(vec![drop_one(0), enter(PART)]);
            t.extend(when(|r| r[9] & CHECKING != 0, asked));
            t.extend(when(|r| r[9] & CHECKING == 0, up()));
            t.push(leave(PART));
            t.extend(when(
                |r| r[7] == 1,
                cat(vec![
                    vec![Op::Use(0)],
                    take(c, PART, 1),
                    drop_one(0),
                    drop_one(1),
                ]),
            ));
            (
                vec![SHARED | 2, SHARED | 1, 0, 0, 0, 0, 0],
                2,
                vec![decide(c, order), t],
            )
        })
        .collect()
}

#[derive(Clone, Copy)]
pub struct List {
    pub announce_releases: bool,
    pub look: bool,
    pub look_acquires: bool,
    pub leave_releases: bool,
    pub look_early: bool,
    pub wait_for_old: bool,
}
pub const LIST: List = List {
    announce_releases: true,
    look: true,
    look_acquires: true,
    leave_releases: true,
    look_early: false,
    wait_for_old: true,
};
/// The list of members, which a task reads without a lock. Two searches publish one list
/// each. The first is freed once every part was seen empty after its bit was taken away.
/// Otherwise the next search looks again, and gives up if a reader may still be inside.
///
/// Locations: 0 and 1 the parts, 2 the published list, 3 and 4 what the lists contain.
/// The objects are the two lists.
pub fn member_list(c: List, own_parts: bool) -> Vec<Model> {
    const LISTED: usize = 2;
    // r3 and r4: the parts. r8: both were seen empty.
    let look = move || {
        let order = if c.look_acquires { Acq } else { Rlx };
        let all = !c.look;
        vec![
            Op::Load(0, 3, order),
            Op::Load(1, 4, order),
            set(move |r| r[8] = u64::from(all || (r[3] | r[4]) & INFLIGHT == 0)),
        ]
    };
    let announce = move |p| {
        vec![
            rmw(p, Rlx, |w| Some(w | CLOSED)),
            rmw(p, if c.announce_releases { AcqRel } else { Acq }, |w| {
                (w & INFLIGHT == 0).then_some(CHECKING)
            }),
        ]
    };
    let search = |list: usize| {
        let clear = (0..2)
            .map(|p| rmw(p, Rlx, |w| Some(w & !CHECKING)))
            .collect();
        let end = if c.look_early {
            vec![look(), clear]
        } else {
            vec![clear, look()]
        };
        cat(vec![
            vec![
                Op::Store(3 + list, 1, Rlx),
                Op::Store(LISTED, 1 + list as u64, Rlx),
            ],
            announce(0),
            // The other part does not empty in time, and the search gives up.
            vec![Op::Either(2)],
            announce(1),
            cat(end),
            when(
                |r| r[8] == 1,
                vec![Op::Free(list), set(move |r| r[7] |= 1 << list)],
            ),
        ])
    };
    let wait = c.wait_for_old;
    let again = when(
        |r| r[7] & 1 == 0,
        cat(vec![
            look(),
            when(|r| r[8] == 1, vec![Op::Free(0), set(|r| r[7] |= 1)]),
        ]),
    );
    let next = when(move |r| r[7] & 1 == 1 || !wait, search(1));
    let s = cat(vec![search(0), again, next]);
    let task = |part: usize| {
        let read = |list: usize| {
            when(
                move |r| r[1] == 1 + list as u64,
                vec![
                    Op::Load(3 + list, 2, Rlx),
                    Op::Assert(
                        "a task reads a list that is not written yet",
                        Rc::new(|r| r[2] == 1),
                    ),
                    Op::Use(list),
                ],
            )
        };
        let mut p = enter(part);
        let mut listed = vec![Op::Load(LISTED, 1, Rlx)];
        listed.extend(read(0));
        listed.extend(read(1));
        p.extend(when(|r| r[9] & CHECKING != 0, listed));
        p.push(rmw(part, if c.leave_releases { Rel } else { Rlx }, |w| {
            Some(w - 1)
        }));
        p
    };
    let twice = |part| cat(vec![task(part), task(part)]);
    let second = if own_parts { twice(1) } else { task(0) };
    vec![(vec![0; 5], 2, vec![s, twice(0), second])]
}
