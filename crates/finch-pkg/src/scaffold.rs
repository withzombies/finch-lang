//! Cargo-style package scaffolding for `finch new <path> [--bin | --lib]`
//! and `finch init [path] [--bin | --lib]`.

use std::fs;
use std::path::Path;

use finchc::scaffold::{Layout, package_name_for};
pub use finchc::scaffold::{ScaffoldError, ScaffoldOutcome};

/// Whether a scaffolded package is a binary application or a shared Finch library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateKind {
    Bin,
    Lib,
}

const BIN: Layout = Layout {
    tool: "finch",
    action: "scaffold",
    manifest: "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n",
    source_file: "main.finch",
    source: "\
func answer() -> Int {
    return 42
}

func main() {
    print(\"Hello from {name}! answer=\\(answer())\")
}

@Test
func testAnswer() {
    #expect(answer() == 42)
}
",
    gitignore: "/target\n/.finch-cache\n",
    default_name: |dir| {
        let path = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        package_name_for(&path, false)
    },
};

const LIB: Layout = Layout {
    source_file: "lib.finch",
    source: "\
pub func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

@Test
func testAdd() {
    #expect(add(20, 22) == 42)
}
",
    ..BIN
};

impl TemplateKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bin => "binary (application)",
            Self::Lib => "library",
        }
    }

    const fn layout(self) -> &'static Layout {
        match self {
            Self::Bin => &BIN,
            Self::Lib => &LIB,
        }
    }
}

/// Creates a new Finch package at `dir` (`finch new <path> [--bin | --lib]`).
pub fn create_new_package(
    dir: &Path,
    kind: TemplateKind,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    kind.layout().create(dir, explicit_name)
}

/// Initializes a Finch package inside an existing directory (`finch init [path] [--bin | --lib]`).
pub fn init_existing_package(
    dir: &Path,
    kind: TemplateKind,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    kind.layout().write(dir, explicit_name)
}
