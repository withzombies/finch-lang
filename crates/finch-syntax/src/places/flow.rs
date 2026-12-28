//! Which place tells that execution came to a point of a body.

/// Execution that got to a point of a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Here {
    /// The last place on the way.
    pub place: u32,
    pub end: End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// Whatever comes to the place also comes to this point.
    Certain,
    /// Something between the place and this point can leave. So the code from
    /// here on needs a place of its own.
    Open,
    /// Nothing comes here.
    Never,
}

impl Here {
    pub(super) const fn at(place: u32) -> Self {
        Self {
            place,
            end: End::Certain,
        }
    }

    pub(super) const fn with(self, end: End) -> Self {
        Self {
            place: self.place,
            end,
        }
    }
}

/// One of the ways that a decision has.
#[derive(Debug, Clone, Copy)]
pub(super) enum Way {
    /// It begins at a place of its own.
    Marked { start: u32, end: Here },
    /// It has no code and no place, such as the skipped side of `&&`.
    Empty,
}

/// Where the ways of a decision at `start` come together again.
pub(super) fn join(start: Here, ways: &[Way]) -> Here {
    let is_whole = |way: &Way| match way {
        Way::Marked { start, end } => *end == Here::at(*start),
        Way::Empty => true,
    };
    if ways.iter().all(is_whole) {
        return start;
    }
    let mut ends = ways.iter().filter_map(|way| match way {
        Way::Marked { end, .. } => (end.end != End::Never).then_some(Some(*end)),
        Way::Empty => Some(None),
    });
    match (ends.next(), ends.next()) {
        (None, _) => start.with(End::Never),
        // Only one way comes here, so its last place tells it.
        (Some(Some(end)), None) if end.end == End::Certain => end,
        _ => start.with(End::Open),
    }
}
