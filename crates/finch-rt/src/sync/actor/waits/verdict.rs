//! What to do about a cycle of waits.

/// What a search has learned about one cycle.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) struct Found {
    /// A wait has changed while the search was reading.
    pub(crate) changed: bool,
    /// A task that is not stuck, or a timeout, can still cancel one of these.
    pub(crate) way_out: bool,
    /// This cycle has had its warning.
    pub(crate) reported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    SearchAgain,
    Trap,
    Warn,
    /// The program goes on. The next task that gets stuck searches again.
    Defer,
}

/// Stopping the program needs proof that nothing can end the cycle, from one
/// consistent reading. Everything else lets it run.
#[cfg_attr(kani, kani::ensures(|out: &Verdict| match *out {
    Verdict::SearchAgain => at.changed,
    Verdict::Trap => !at.changed && !at.way_out,
    Verdict::Warn => !at.changed && at.way_out && !at.reported,
    Verdict::Defer => !at.changed && at.way_out && at.reported,
}))]
pub(crate) fn decide(at: Found) -> Verdict {
    if at.changed {
        Verdict::SearchAgain
    } else if !at.way_out {
        Verdict::Trap
    } else if !at.reported {
        Verdict::Warn
    } else {
        Verdict::Defer
    }
}
