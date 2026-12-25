//! One search for unreachable groups of shared objects, in short pieces.
//!
//! 1. **Read.** Leave a note on each root in the [`super::roots`], so that its
//!    death is reported. Then follow the fields. An idle actor and a free mutex get a
//!    note before their fields are read, so that a call or a lock is reported.
//!    One that is in use is alive, with all that is known to come after it.
//! 2. **Compare.** An object with more claims than the graph explains is
//!    alive, with all that it leads to.
//! 3. **Confirm.** Compare those that are left once more, while tasks report
//!    each reference that they take. [`super::gate`] explains why. Decide.
//! 4. **Detach.** Remove weak references and reserve a claim for teardown.
//!    Nobody can reach these objects, so nobody waits.
//!
//! The search holds no claim on what it reads. An object stays in memory as
//! long as the field through which the search found it does not change. Only
//! the owner of an actor's turn or of a mutex changes such a field, or the
//! teardown of a dead owner. All of them report to the [`super::desk`] first.
//!
//! A reference can also **move** without a change of any count. A task locks a
//! mutex, takes `x` out of it and keeps it, or puts it into another mutex. The
//! count of `x` still fits what the search has read. Therefore "all that it
//! leads to" always means the fields as the search has **read** them, never as
//! they are now. The lock was reported before `x` moved. So `x` is set aside
//! with the mutex, although the mutex does not lead there any more, and also if
//! it is gone. If the search reads `x` in its new place as well, it finds more
//! fields than claims, which keeps `x` too. The same holds for the field of an
//! actor and the start of a turn. (`proof_search_moved`)
//!
//! This assumes that a call reports on the thread on which it began. A task
//! cannot move to another thread in between, because it does not suspend.

use std::sync::atomic::Ordering;

use super::desk::{Quiet, Session};
use super::gate::Check;
#[cfg(not(kani))]
use super::graph::Graph;
use super::graph::State;
use super::{Object, pace, retire, roots};
use crate::arc::cycles::collect_child_edge;
use crate::arc::retire::Retired;
use crate::collections::visit::visit_some;
#[cfg(kani)]
use crate::kani_proofs::graph::{Graph, list};
use crate::sync::{actor, mutex};

/// What one piece may cost while the search holds the desk. An element of an
/// array costs one, and any object [`OBJECT`] more.
pub(super) const PIECE: usize = if cfg!(kani) {
    // Two objects and a look at the end of the list.
    3 * OBJECT
} else if cfg!(miri) {
    OBJECT
} else {
    1024
};
const OBJECT: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    /// Leave notes on all roots.
    Roots,
    Read,
    /// Compare the counts, so that few objects have to be announced.
    Compare,
    /// List what looks dead, and announce it.
    List,
    /// Compare the counts of these again, while tasks report references. This
    /// must be over soon: a task that loads a weak reference meanwhile keeps
    /// the group for another search.
    Confirm,
    Decide,
    Detach,
    /// Free the memory of the search and take the notes back.
    Clear,
    Done,
}

/// How many announcements a search tries. Then it ends, and the next search
/// finds the same group again.
const REFUSALS: u8 = 10;

enum Announced {
    Yes,
    NothingDead,
    /// A thread stays inside a retain.
    Refused,
}

pub(crate) struct Search {
    graph: Graph,
    /// The next object in this phase, or part of the table of roots.
    at: usize,
    phase: Phase,
    /// The actors with a note in the table of turns.
    noted: Vec<usize>,
    retired: Vec<Retired>,
    /// What to tell the table of roots, if the search began there: how many
    /// have survived, and how many objects the next search has to read again.
    outcome: Option<(usize, usize)>,
    /// How many roots this search began with.
    listed: usize,
    /// How many objects were alive only below a dead one.
    below_dead: usize,
    /// How often a retain was in the way of the last comparison.
    refusals: u8,
    refused: bool,
    // Dropped in this order. Tasks stop reporting references before the desk
    // closes.
    check: Option<Check>,
    session: Option<Session>,
}

// SAFETY: Whoever has the lock around a search is the only one to use it. The
// objects behind its addresses are shared, and it reads them only while the
// notes and the desk keep them as they are. That holds on any thread.
// KANI: proof_actor_search_group
unsafe impl Send for Search {}

impl Search {
    /// A search from every root.
    pub(crate) fn everything() -> Self {
        let mut search = Self::begin(list);
        roots::begin();
        search.outcome = Some((0, 0));
        search.phase = Phase::Roots;
        search
    }

    /// A search from these objects. `roots` leaves notes in the table of roots
    /// and returns them. The desk is open by then.
    pub(crate) fn begin(roots: impl FnOnce() -> Vec<Object>) -> Self {
        let session = Some(Session::open());
        Self {
            graph: Graph::new(roots()),
            at: 0,
            phase: Phase::Read,
            noted: list(),
            retired: list(),
            outcome: None,
            listed: 0,
            below_dead: 0,
            refusals: 0,
            refused: false,
            check: None,
            session,
        }
    }

    /// Does one piece. Returns whether the search goes on.
    pub(crate) fn step(&mut self) -> bool {
        self.refused = false;
        let more = match self.phase {
            Phase::Roots => self.roots(),
            Phase::Read => self.read(),
            Phase::Compare => self.compare(Graph::at),
            Phase::Confirm => self.compare(Graph::candidate),
            Phase::List => self.list(),
            Phase::Decide => !self.decide(),
            Phase::Detach => self.detach(),
            Phase::Clear => self.clear(),
            Phase::Done => return false,
        };
        if !more {
            self.at = 0;
            self.phase = match self.phase {
                Phase::Roots => Phase::Read,
                Phase::Read => Phase::Compare,
                Phase::Compare => {
                    self.graph.begin_list();
                    Phase::List
                }
                Phase::List => match self.announce() {
                    Announced::Yes => Phase::Confirm,
                    Announced::NothingDead => Phase::Clear,
                    Announced::Refused => {
                        self.refused = true;
                        self.refusals += 1;
                        if self.refusals < REFUSALS {
                            self.graph.begin_list();
                            Phase::List
                        } else {
                            Phase::Clear
                        }
                    }
                },
                Phase::Confirm => Phase::Decide,
                Phase::Decide => Phase::Detach,
                Phase::Detach => Phase::Clear,
                Phase::Clear | Phase::Done => Phase::Done,
            };
            if self.phase == Phase::Clear {
                // The search reads nothing any more. In this order, tasks stop
                // reporting references before the desk closes.
                self.check = None;
                self.session = None;
                if let Some((_, objects)) = &mut self.outcome {
                    let dead = self.retired.len() + self.below_dead;
                    *objects = self.graph.len().saturating_sub(dead);
                }
            }
        }
        true
    }

    fn roots(&mut self) -> bool {
        let Some(found) = roots::note_some(self.at) else {
            return false;
        };
        self.listed += found.len();
        self.graph.add_roots(found);
        self.at += 1;
        true
    }

    /// Takes the desk once everything that was reported is set aside, with all
    /// that it leads to. Returns nothing if that needs another piece.
    fn listen(&mut self) -> Option<Quiet> {
        if !self.graph.settle(PIECE) {
            return None;
        }
        self.session.as_ref()?.listen(|reports| {
            self.graph.keep_reported(reports);
            self.graph.settle(PIECE)
        })
    }

    fn list(&mut self) -> bool {
        !self.graph.settle(PIECE) || self.graph.list_some(PIECE)
    }

    /// Begins the last comparison, if anything can be dead.
    fn announce(&mut self) -> Announced {
        let members = self.graph.take_members();
        if members.is_empty() {
            return Announced::NothingDead;
        }
        self.check = Check::begin(members);
        if self.check.is_some() {
            Announced::Yes
        } else {
            Announced::Refused
        }
    }

    /// Whether the last step met a thread inside a retain. It is probably
    /// waiting for a processor, so trying again at once is of no use.
    pub(crate) fn is_refused(&self) -> bool {
        self.refused
    }

    /// Whether tasks have to report the references that they take.
    pub(crate) fn is_announced(&self) -> bool {
        self.check.is_some()
    }

    /// Whether the search has declared a group dead that it still has to
    /// detach.
    pub(crate) fn has_decided(&self) -> bool {
        self.phase == Phase::Detach
    }

    /// Returns false if a report has to be followed first.
    fn decide(&mut self) -> bool {
        let Some(desk) = self.listen() else {
            return false;
        };
        desk.decide(self.graph.take_revived());
        true
    }

    /// The search from the first comparison on, with a chance to get in its way
    /// before each phase. Each root is read already and has these fields. The
    /// solver cannot see which phase comes next in `step`, and would follow
    /// all of them each time.
    #[cfg(any(kani, feature = "kani-check"))]
    pub(crate) fn run(
        mut self,
        fields: &[(Object, &[Object])],
        mut before: impl FnMut(Phase),
    ) -> Vec<Retired> {
        for &(obj, edges) in fields {
            self.graph.add(obj, edges, State::Read);
        }
        before(Phase::Compare);
        self.whole(|search| search.compare(Graph::at));
        self.graph.begin_list();
        self.whole(Self::list);
        before(Phase::Confirm);
        if matches!(self.announce(), Announced::Yes) {
            self.whole(|search| search.compare(Graph::candidate));
            before(Phase::Detach);
            self.whole(|search| !search.decide());
            self.whole(Self::detach);
        }
        self.finish()
    }

    /// The first phase of a search from given objects, and what it has found.
    #[cfg(any(kani, feature = "kani-check"))]
    pub(crate) fn read_all(&mut self) -> &Graph {
        self.whole(Self::read);
        &self.graph
    }

    /// All pieces of one phase. The graph of a proof fits into one.
    #[cfg(any(kani, feature = "kani-check"))]
    fn whole(&mut self, piece: impl Fn(&mut Self) -> bool) {
        if cfg!(kani) {
            assert!(!piece(self), "the graph needs a second piece");
        } else {
            while piece(self) {}
        }
        self.at = 0;
    }

    fn read(&mut self) -> bool {
        let Some(desk) = self.listen() else {
            return true;
        };
        let mut room = PIECE;
        let mut edges = list();
        while room >= OBJECT {
            let Some(obj) = self.graph.at(self.at) else {
                return false;
            };
            room -= OBJECT;
            if let State::Unread(from) = self.graph.state(obj) {
                edges.clear();
                // SAFETY: No report is waiting, and this object was not set
                // aside. So all fields that led here are unchanged, and it is
                // still in memory. Holding the desk keeps it so.
                // KANI: proof_actor_search_read
                let next = unsafe { self.read_fields(obj, from, room, &mut edges) };
                room = room.saturating_sub(edges.len());
                match next {
                    Found::InUse => {
                        self.graph.keep([obj]);
                        // An array may have been read in part.
                        if !self.graph.settle(room) {
                            break;
                        }
                    }
                    Found::Until(next) => {
                        self.graph.add(obj, &edges, State::Unread(next));
                        break;
                    }
                    Found::All => self.graph.add(obj, &edges, State::Read),
                }
            }
            self.at += 1;
        }
        drop(desk);
        true
    }

    /// Appends the strong fields from position `from` on, one entry for each
    /// claim.
    ///
    /// Nobody may write one of these fields without a report. Each kind of
    /// object has its own guarantor:
    ///
    /// - The note answers for an actor and a mutex. It is refused if one of
    ///   them is in use.
    /// - The type checker answers for an object that several tasks can share.
    ///   It accepts only a class with fixed fields and a closure that writes
    ///   no capture (E0421, E0422). A shared buffer is copied before it
    ///   changes.
    /// - Only the actor or mutex that leads here can reach any other object.
    ///
    /// A new kind of object whose fields change while tasks share it needs a
    /// flag here and a note of its own.
    ///
    /// # Safety
    /// `obj` is live, and its memory stays until the caller drops the desk.
    // KANI: proof_actor_edges_alias_accounting
    #[cfg_attr(kani, kani::requires(!obj.is_null() && crate::kani_proofs::arc::live_or_empty(obj)))]
    pub(crate) unsafe fn read_fields(
        &mut self,
        obj: Object,
        from: usize,
        limit: usize,
        edges: &mut Vec<Object>,
    ) -> Found {
        // SAFETY: The caller keeps the allocation and its descriptor alive.
        // KANI: proof_actor_edges_alias_accounting
        let (header, desc) = unsafe { (&*obj, (*obj).desc()) };
        // A task still has to look at an object on its list of suspects. The same
        // bit of a shared object means that this is a root.
        let suspect = header.is_buffered() && header.is_local(Ordering::Acquire);
        if desc.visit_strong.is_none() || desc.drop_hook.is_some() || suspect {
            return Found::InUse;
        }
        // SAFETY: The offset of the descriptor is inside the live allocation.
        // KANI: proof_actor_edges_alias_accounting
        let payload = unsafe { obj.cast::<u8>().add(desc.payload_offset) };
        if desc.flags.is_actor() {
            if !actor::note_if_idle(obj.addr()) {
                return Found::InUse;
            }
            self.noted.push(obj.addr());
        } else if desc.flags.is_mutex() {
            // SAFETY: An object with this flag has its lock behind the
            // header, as long as it lives.
            // KANI: proof_actor_edges_mutex
            if !unsafe { mutex::note_if_free(obj.cast()) } {
                return Found::InUse;
            }
        }
        // SAFETY: Whoever changes the fields has to take the note away and
        // report first, which waits for the desk. `edges` outlives the visit.
        // KANI: proof_actor_edges_alias_accounting
        let next = unsafe {
            visit_some(
                desc,
                payload,
                from..from.saturating_add(limit.max(1)),
                collect_child_edge,
                core::ptr::from_mut(edges).cast(),
            )
        };
        next.map_or(Found::All, Found::Until)
    }

    /// Looks at the counts of the objects that `pick` gives.
    fn compare(&mut self, pick: impl Fn(&Graph, usize) -> Option<Object>) -> bool {
        let Some(desk) = self.listen() else {
            return true;
        };
        let mut claimed = list();
        let mut more = true;
        for _ in 0..PIECE / OBJECT {
            let Some(obj) = pick(&self.graph, self.at) else {
                more = false;
                break;
            };
            self.at += 1;
            if self.graph.state(obj) == State::Read {
                // SAFETY: As in `read`, no field that leads here has changed.
                // KANI: proof_actor_search_group
                let count = unsafe { (*obj).count.load(Ordering::Acquire) };
                if self.graph.is_claimed(obj, count) {
                    claimed.push(obj);
                }
            }
        }
        drop(desk);
        self.graph.keep(claimed);
        more
    }

    fn detach(&mut self) -> bool {
        // Room that is never used costs nothing. A list that grows would copy
        // a large group in one step.
        #[cfg(not(kani))]
        if self.at == 0 {
            self.retired.reserve_exact(self.graph.candidate_count());
        }
        for _ in 0..PIECE / OBJECT {
            let Some(obj) = self.graph.candidate(self.at) else {
                return false;
            };
            self.at += 1;
            if let Some(dead) = self.graph.dead(obj) {
                self.below_dead += self.graph.drop_edges(&dead.edges);
                // SAFETY: The decision proved that no claim, turn or weak
                // reference from outside can reach this group. Tasks still ask
                // the desk before they use a weak one.
                // KANI: proof_actor_search_group
                self.retired
                    .push(unsafe { retire(obj, dead.incoming, dead.edges) });
            }
        }
        true
    }

    fn clear(&mut self) -> bool {
        for _ in 0..PIECE / OBJECT {
            if let Some(actor) = self.noted.pop() {
                actor::forget_note(actor);
            }
        }
        self.graph.clear_some(PIECE) | self.settle() || !self.noted.is_empty()
    }

    /// Takes the notes in one part of the table of roots back. After the last
    /// one it is known when the next search is due.
    fn settle(&mut self) -> bool {
        let Some((survivors, objects)) = &mut self.outcome else {
            return false;
        };
        if let Some(more) = roots::forget_notes(self.at) {
            *survivors += more;
            self.at += 1;
            return true;
        }
        // A search that gave up does not know what is dead.
        if self.refusals < REFUSALS {
            roots::settle(*survivors, *objects);
            pace::settle(self.listed, roots::limit());
        }
        self.outcome = None;
        false
    }

    #[cfg(test)]
    pub(super) fn is_over(&self) -> bool {
        self.phase == Phase::Done
    }

    /// How many objects the search has found.
    #[cfg(test)]
    pub(super) fn found(&self) -> usize {
        self.graph.len()
    }

    /// The dead group, once the search does not need it any more. Only the
    /// memory of the search is left then.
    pub(crate) fn take_retired(&mut self) -> Vec<Retired> {
        if matches!(self.phase, Phase::Clear | Phase::Done) {
            core::mem::take(&mut self.retired)
        } else {
            list()
        }
    }

    /// Ends the search and returns the dead group for teardown.
    pub(crate) fn finish(mut self) -> Vec<Retired> {
        core::mem::take(&mut self.retired)
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        for &actor in &self.noted {
            actor::forget_note(actor);
        }
    }
}

pub(crate) enum Found {
    /// Leave this object alone. It is alive as far as the search knows.
    InUse,
    /// There is more from this position on.
    Until(usize),
    All,
}

#[cfg(not(kani))]
fn list<T>() -> Vec<T> {
    Vec::new()
}
