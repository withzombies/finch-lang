//! The list of all kinds. The report, the comments that allow one, `--only`,
//! `--also`, the table in the guide and its test read it here.

use finch_syntax::allow_comments::Allowed;
use serde::{Deserialize, Serialize};

use crate::interface::{Make, Place, Statement, Transform};
use crate::transforms::{
    Arithmetic, Bits, Border, Condition, Equal, Exact, Fallback, Flag, Ignore, Jump, LeftOut,
    Library, Logic, Missing, Negate, OtherNumber, Plain, Range, Side, Unsigned,
};

struct Entry {
    transform: &'static dyn Transform,
    /// What it changes, in the words of the guide.
    change: &'static str,
    /// Without it, only `--also` or `--only` select the kind.
    runs: bool,
}

const fn runs(transform: &'static dyn Transform, change: &'static str) -> Entry {
    Entry {
        transform,
        change,
        runs: true,
    }
}

const fn asked(transform: &'static dyn Transform, change: &'static str) -> Entry {
    Entry {
        transform,
        change,
        runs: false,
    }
}

/// The order decides which entry a line of source shows first.
static CATALOG: [Entry; 31] = [
    runs(
        &Library("strings"),
        "`prefix` and `suffix`, `trimmed` left out, and the like",
    ),
    runs(
        &Library("collections"),
        "`last` to `first`, `sorted` left out, and the like",
    ),
    runs(
        &Library("numbers"),
        "`min` and `max`, another `RoundingMode`, `abs` left out, and the like",
    ),
    runs(
        &Library("dates"),
        "`addingMonths` and `addingDays`, `next` and `previous`, and the like",
    ),
    runs(&Library("files"), "`fs.append` to `fs.writeString`"),
    runs(
        &Library("database"),
        "`sql.withTransaction` runs its block without a transaction",
    ),
    runs(
        &Library("web"),
        "A header, a query parameter or `errorForStatus` left out",
    ),
    runs(
        &Library("security"),
        "`verifyPassword` or the check of a signature always succeeds",
    ),
    runs(&Library("tasks"), "`tasks.retry` tries once"),
    runs(
        &LeftOut {
            name: "call",
            statement: Statement::Call,
        },
        "A call whose result nobody uses is left out",
    ),
    runs(
        &LeftOut {
            name: "store",
            statement: Statement::Store,
        },
        "`x = e` is left out",
    ),
    asked(&Ignore, "`save()?` goes on after an error"),
    runs(&Condition, "A condition is always true, or always false"),
    runs(&Negate, "A condition is reversed"),
    runs(&Missing, "`if let`, `guard let` and `?.` find `nil`"),
    runs(&Fallback, "`a ?? b` and `a.unwrapOr(b)` to `b`"),
    runs(
        &LeftOut {
            name: "loop",
            statement: Statement::Loop,
        },
        "A `for` loop runs no round",
    ),
    runs(&Jump, "`continue` to `break`"),
    asked(&Border, "`<` and `<=`, `>` and `>=`"),
    asked(&Exact, "`<` and `>` to `!=`, `<=` and `>=` to `==`"),
    runs(&Equal, "`==` and `!=`"),
    runs(&Library("order"), "`.less` and `.greater`"),
    runs(&Logic, "`&&` and `\\|\\|`"),
    runs(&Side, "`a && b` to `a` or `b`, the same for `\\|\\|`"),
    runs(
        &Arithmetic,
        "`+` and `-`, `*` and `/`, `%` to `*`, also in `+=` and `&+`",
    ),
    runs(&Plain, "`x += e` to `x = e`"),
    runs(&Bits, "`&` and `\\|`, `^` to `&`, `<<` and `>>`"),
    runs(&Unsigned, "`-a` to `a`, `!a` to `a`"),
    asked(&Range, "`..<` and `...`"),
    runs(&Flag, "`true` and `false`, where written"),
    asked(
        &OtherNumber,
        "A written number plus one, minus one, or zero",
    ),
];

/// One kind of change, in the order of the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Kind(u8);

impl Kind {
    pub fn all() -> impl Iterator<Item = Self> {
        (0..).map(Self).take(CATALOG.len())
    }

    /// The kinds that run without being asked for.
    pub fn default_set() -> Vec<Self> {
        Self::all().filter(|kind| kind.runs()).collect()
    }

    fn entry(self) -> &'static Entry {
        // Only `all` makes a kind.
        &CATALOG[usize::from(self.0)]
    }

    pub fn name(self) -> &'static str {
        self.entry().transform.name()
    }

    /// What it changes, as a cell of a table in Markdown.
    pub fn change(self) -> &'static str {
        self.entry().change
    }

    /// Whether it runs without being asked for.
    pub fn runs(self) -> bool {
        self.entry().runs
    }

    /// What was true of the values if `form` never gave another one.
    pub fn unseen(self, form: &str) -> &'static str {
        self.entry().transform.unseen(form)
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::all().find(|kind| kind.name() == name)
    }

    pub(crate) fn forms(self, here: Place<'_>, make: &mut Make<'_>) {
        self.entry().transform.forms(here, make);
    }
}

impl From<Kind> for String {
    fn from(kind: Kind) -> Self {
        kind.name().to_owned()
    }
}

impl TryFrom<String> for Kind {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        Self::named(&name).ok_or_else(|| format!("no kind of change has the name `{name}`"))
    }
}

impl Allowed for Kind {
    const TOOL: &'static str = "finch-mutate";

    fn all() -> Vec<Self> {
        Self::all().collect()
    }

    fn parse(name: &str) -> Option<Self> {
        Self::named(name)
    }
}
