//! The places of a source file: where execution can take a way that it did not
//! have to take. `finch test --coverage` lists those that no test reaches.
//!
//! Only written code has places. The compiler puts a mark at the [`Anchor`] of
//! each one, and the runner knows the rest from here.
//!
//! The [walk](walk) decides from the syntax alone. Its matches name every form,
//! so a new one does not compile without an answer.

mod flow;
mod walk;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use finch_diagnostics::{SourceMap, Span};
use serde::{Deserialize, Serialize};

use crate::allow_comments::{AllowMap, Allowed};
use crate::ast::SourceFile;

/// Where execution can go another way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlaceKind {
    /// The start of a function, method, `init` or computed property.
    Function,
    Closure,
    /// The closure of `result.mapError { ... }`, which runs for an error only.
    MapError,
    /// The first branch of an `if`.
    Then,
    /// A written `else`, also the one of a `guard`.
    Else,
    /// The way past an `if` without `else`.
    PastIf,
    Arm,
    Loop,
    /// The right side of `&&`, `||` or `??`.
    AfterAnd,
    AfterOr,
    AfterNil,
    /// The rest of a chain after `?.`.
    Chain,
    /// The way past the rest of a chain.
    PastChain,
    /// The early return of `?`.
    Error,
    /// The code after a statement that can leave its block.
    Rest,
}

impl PlaceKind {
    /// What the list says if no test comes here.
    pub const fn unreached(self) -> &'static str {
        match self {
            Self::Function => "no test calls it",
            Self::Closure | Self::Then | Self::Else | Self::Arm | Self::Loop | Self::Rest => {
                "never runs"
            }
            Self::PastIf => "the condition is always true",
            Self::AfterAnd => "the left side is always false",
            Self::AfterOr => "the left side is always true",
            Self::AfterNil | Self::PastChain => "always has a value",
            Self::Chain => "is always `nil`",
            Self::MapError | Self::Error => "never fails",
        }
    }

    /// Whether only a missing value leads here: the right side of `??`, or the way
    /// past `a?.b`.
    pub const fn is_way_of_nil(self) -> bool {
        matches!(self, Self::AfterNil | Self::PastChain)
    }

    /// Whether the place is one of the ways that its [`Place::decision`] has.
    pub const fn is_branch(self) -> bool {
        !matches!(
            self,
            Self::Function | Self::Closure | Self::MapError | Self::Rest
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub kind: PlaceKind,
    /// The source that names it, such as `if a < b`. It can have several lines.
    pub text: String,
    /// The place around it. Nothing comes here before it comes there.
    pub parent: Option<u32>,
    /// The place whose source holds this one. It differs from `parent` where a
    /// right side has to run first: `if a && b` is not in the source of `b`.
    pub around: Option<u32>,
    /// What decides whether something comes here. All branches of one decision
    /// have the same number, and no other place has it.
    pub decision: u32,
    /// The first and last line of what decides. For a function this is its
    /// signature.
    pub decided: (u32, u32),
    /// The lines that an entry shows. The first is 1.
    pub first: u32,
    pub last: u32,
    /// The lines with code that belongs to this place and to none inside it.
    pub lines: Vec<u32>,
    pub is_allowed: bool,
}

/// A point of a typed body. Each typed node has the span of the written one that
/// it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Anchor {
    pub point: Point,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Point {
    /// The start of a block that is the body of a function, a closure, a loop
    /// or the `else` of a `guard`.
    Body,
    /// The branches of an `if` or of a chain with `?.`.
    Then,
    Else,
    /// After the pattern and the guard of a `match` arm.
    Arm,
    /// Before the right side of an operator that may skip it.
    Right,
    /// Where `?` has found an error, or that of a `par let`.
    Error,
    ParError,
    /// Before a statement or the value of a block.
    Before,
}

/// The places of one file, in the order of the walk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePlaces {
    pub path: PathBuf,
    pub places: Vec<Place>,
}

/// What a mark does when a test comes to its place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MarkUse {
    /// Tell the runner the first time, for `finch test --coverage`.
    #[default]
    Tell,
    /// Count each time, for `finch fuzz`.
    Count,
}

/// Which mark of a program stands at an anchor.
#[derive(Debug, Clone, Default)]
pub struct Marks {
    pub mark_use: MarkUse,
    numbers: HashMap<Anchor, u32>,
    count: u32,
}

impl Marks {
    /// Give the next marks to the places of a file. The first one gets the
    /// number of marks before it.
    pub fn add(&mut self, places: &FilePlaces, anchors: &[(Anchor, u32)]) {
        let first = self.count;
        let numbered = anchors
            .iter()
            .map(|(anchor, place)| (*anchor, first + place));
        self.numbers.extend(numbered);
        self.count += u32::try_from(places.places.len()).unwrap_or(u32::MAX);
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn at(&self, point: Point, span: Span) -> Option<u32> {
        self.numbers.get(&Anchor { point, span }).copied()
    }
}

/// The name in `// finch-coverage: allow(untested)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Untested;

impl Allowed for Untested {
    const TOOL: &'static str = "finch-coverage";

    fn all() -> Vec<Self> {
        vec![Self]
    }

    fn parse(name: &str) -> Option<Self> {
        (name == "untested").then_some(Self)
    }
}

/// Find the places of `ast`, and where the program can mark each one by its
/// position in the list. Several anchors can stand for one place. The code of a
/// test has places only to [`MarkUse::Count`]: which way a test goes says something
/// about its values, and nobody asks whether a test reaches itself.
pub fn find(
    sources: &SourceMap,
    ast: &SourceFile,
    mark_use: MarkUse,
) -> Option<(FilePlaces, Vec<(Anchor, u32)>)> {
    let source = sources.get(ast.file)?;
    let allowed = AllowMap::<Untested>::build(sources, &BTreeMap::from([(ast.file, ast)]));
    let is_allowed = |span| allowed.is_allowed(sources, span, Untested);
    let (places, anchors) = walk::walk(source, ast, &is_allowed, mark_use);
    let path = PathBuf::from(source.name());
    Some((FilePlaces { path, places }, anchors))
}

#[cfg(test)]
mod tests;
