//! Packages from git repositories, with the real `finch` and `git`. Each test
//! has its own home folder, so the store of whoever runs it is not touched.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        world.write(
            "home/.gitconfig",
            "[user]\nname = t\nemail = t@example.org\n",
        );
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn run(&self, program: &str, folder: &str, args: &[&str]) -> Output {
        Command::new(program)
            .args(args)
            .current_dir(self.path(folder))
            .env("HOME", self.path("home"))
            .env("CARGO_HOME", self.path("cargo"))
            .env("RUSTUP_HOME", rustup_home())
            .env_remove("XDG_CONFIG_HOME")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // As in a hook, where git points at another repository.
            .env("GIT_DIR", self.path("nowhere"))
            .env("GIT_OBJECT_DIRECTORY", self.path("nowhere"))
            .output()
            .unwrap()
    }

    fn git(&self, folder: &str, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.path(folder))
            .env("HOME", self.path("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Commits everything in a folder and answers with the commit.
    fn commit(&self, folder: &str) -> String {
        if !self.path(folder).join(".git").exists() {
            self.git(folder, &["init", "-q", "-b", "main"]);
        }
        self.git(folder, &["add", "-A"]);
        self.git(folder, &["commit", "-q", "-m", "x"]);
        self.git(folder, &["rev-parse", "HEAD"])
    }

    fn source(&self, name: &str, folder: &str, rev: &str) -> String {
        let git = self.path(folder);
        format!(
            "[sources.{name}]\ngit = \"file://{}\"\nrev = \"{rev}\"\n",
            git.display()
        )
    }

    fn package(&self, folder: &str, rest: &str, code: &str) {
        let name = Path::new(folder).file_name().unwrap().to_str().unwrap();
        self.write(
            &format!("{folder}/finch.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}"),
        );
        let file = if code.contains("func main") {
            "main"
        } else {
            "lib"
        };
        self.write(&format!("{folder}/src/{file}.finch"), code);
    }

    /// A repository with two packages in a workspace. `greet` uses `words`.
    fn birds(&self) -> String {
        self.write(
            "birds/finch.toml",
            "[workspace]\nmembers = [\"crates/greet\", \"crates/words\"]\n[workspace.dependencies]\nwords = { path = \"crates/words\" }\n",
        );
        self.package(
            "birds/crates/greet",
            "[dependencies]\nwords = { workspace = true }\n",
            "import words\npub func greet() -> String { words.word() + \"!\" }\n",
        );
        self.package(
            "birds/crates/words",
            "",
            "pub func word() -> String { \"tweet\" }\n",
        );
        self.commit("birds")
    }

    fn app(&self, rest: &str) {
        self.package(
            "app",
            rest,
            "import greet\nfunc main() { print(greet.greet()) }\n",
        );
    }

    fn finch(&self, args: &[&str]) -> Output {
        self.run(env!("CARGO_BIN_EXE_finch"), "app", args)
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let output = self.finch(args);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }

    #[track_caller]
    fn fails(&self, args: &[&str], parts: &[&str]) {
        let output = self.finch(args);
        let text = text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        for part in parts {
            assert!(text.contains(part), "{args:?}: no {part:?} in\n{text}");
        }
    }

    fn lock(&self) -> String {
        fs::read_to_string(self.path("app/finch.lock")).unwrap()
    }

    fn stored(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.path("home/.finch/sources")) else {
            return Vec::new();
        };
        // Beside a copy there may be a file with what was left out of it.
        let copies = entries.map(|e| e.unwrap()).filter(|e| e.path().is_dir());
        copies
            .map(|e| e.file_name().into_string().unwrap())
            .collect()
    }

    fn empty_store(&self) {
        fs::remove_dir_all(self.path("home/.finch")).unwrap();
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

fn rustup_home() -> PathBuf {
    let default = || Path::new(&std::env::var_os("HOME").unwrap()).join(".rustup");
    std::env::var_os("RUSTUP_HOME").map_or_else(default, PathBuf::from)
}

const GREET: &str = "[dependencies]\ngreet = { from = \"birds\" }\n";

#[test]
fn a_package_from_a_repository_builds_from_the_lock_alone() {
    let world = World::new();
    let rev = world.birds();
    let source = world.source("birds", "birds", &rev);
    world.app(&(GREET.to_owned() + &source));

    // Only `fetch` writes the lock.
    world.fails(
        &["check"],
        &["finch.lock has no entry for `birds`", "run `finch fetch`"],
    );
    assert!(!world.path("app/finch.lock").exists());
    assert!(world.ok(&["fetch"]).contains("Wrote finch.lock"));
    let lock = world.lock();
    assert!(lock.contains(&rev), "{lock}");
    assert!(world.ok(&["fetch"]).contains("Unchanged finch.lock"));
    assert!(!world.path("nowhere").exists());
    assert!(world.ok(&["check", "--offline"]).contains("Finished"));
    let tree = world.ok(&["tree", "--offline"]);
    let words = format!("words v0.1.0 (birds at {})", &rev[..12]);
    assert!(tree.contains(&words), "{tree}");
    assert!(world.ok(&["metadata"]).contains("greet"));

    // A second machine: the lock says what to download.
    world.empty_store();
    world.fails(&["check", "--offline"], &["is not on this machine"]);
    world.fails(&["metadata"], &["is not on this machine"]);
    assert!(world.ok(&["fmt", "--check"]).is_empty());
    assert!(world.stored().is_empty());
    assert!(world.ok(&["check"]).contains("Fetching birds"));
    assert_eq!(world.lock(), lock);

    // The store is enough when the repository is gone.
    fs::remove_dir_all(world.path("birds")).unwrap();
    world.ok(&["check"]);
    assert!(!world.ok(&["check"]).contains("Fetching"));
    world.ok(&["clean"]);
}

/// The interpreter loads a package as `finch build` does. It once used the
/// loader of `finchc`, which refuses `from` and said to use `finch`.
#[test]
fn the_interpreter_runs_a_package_from_a_repository() {
    let world = World::new();
    let rev = world.birds();
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &rev)));
    world.fails(&["interpret"], &["run `finch fetch`"]);
    world.ok(&["fetch"]);
    let output = world.finch(&["interpret"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(output.stdout, b"tweet!\n");
    assert!(output.stderr.is_empty(), "{}", text(&output));
    let compared = world.finch(&["interpret", "--compare", "finch.toml"]);
    assert_eq!(compared.stdout, b"tweet!\n", "{}", text(&compared));
    assert!(!world.path("app/target").exists());
}

#[test]
fn a_new_commit_needs_a_new_fetch() {
    let world = World::new();
    let old = world.birds();
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &old)));
    world.ok(&["fetch"]);
    world.package(
        "birds/crates/words",
        "",
        "pub func word() -> String { \"chirp\" }\n",
    );
    let new = world.commit("birds");
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &new)));
    world.fails(&["check"], &["has no entry for `birds`"]);
    world.ok(&["fetch"]);
    let lock = world.lock();
    assert!(lock.contains(&new) && !lock.contains(&old), "{lock}");
    // An address with `.git` or `/` is the same repository.
    let source = world
        .source("birds", "birds", &new)
        .replace("birds\"\nrev", "birds/\"\nrev");
    world.app(&(GREET.to_owned() + &source));
    world.ok(&["check", "--offline"]);
}

#[test]
fn other_files_than_the_lock_names_are_never_used() {
    let world = World::new();
    let rev = world.birds();
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &rev)));
    world.ok(&["fetch"]);
    world.empty_store();
    let hash = world.lock().split("sha256 = \"").nth(1).unwrap()[..64].to_owned();
    let changed = world.lock().replace(&hash, &"0".repeat(64));
    world.write("app/finch.lock", &changed);
    for command in ["check", "fetch"] {
        world.fails(
            &[command],
            &["are not those that finch.lock was written for", &hash],
        );
    }
    assert_eq!(world.lock(), changed);
    assert!(world.stored().is_empty());
}

#[test]
fn a_server_that_gives_out_only_branches_works_too() {
    let world = World::new();
    let old = world.birds();
    world.write("birds/more", "x");
    world.commit("birds");
    world.write("home/.gitconfig", "[protocol]\nversion = 0\n");
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &old)));
    world.ok(&["fetch"]);
    world.fails_for_missing_commit();
}

impl World {
    fn fails_for_missing_commit(&self) {
        let rev = "0123456789".repeat(4);
        self.app(&(GREET.to_owned() + &self.source("birds", "birds", &rev)));
        self.fails(&["fetch"], &["has no commit 0123456789"]);
        self.app(&(GREET.to_owned() + &self.source("birds", "missing", &rev)));
        self.fails(&["fetch"], &["cannot download file://"]);
    }
}

#[test]
fn the_project_names_every_repository() {
    let world = World::new();
    let rev = world.birds();
    let source = world.source("birds", "birds", &rev);
    world.package(
        "song",
        &format!(
            "[dependencies]\ngreet = {{ from = \"their_name\" }}\n{}",
            source.replace("birds]", "their_name]")
        ),
        "import greet\npub func song() -> String { greet.greet() }\n",
    );
    let app = |rest: &str| {
        let code = "import song\nfunc main() { print(song.song()) }\n";
        world.package(
            "app",
            &format!("[dependencies]\nsong = {{ path = \"../song\" }}\n{rest}"),
            code,
        );
    };
    app("");
    world.fails(
        &["fetch"],
        &[
            "`song` (",
            "which this project does not name",
            "[sources.their_name]",
            &format!("rev = \"{rev}\""),
        ],
    );
    app(&source);
    world.ok(&["fetch"]);
    world.ok(&["check"]);

    // The commit of the project counts, not that of the package.
    world.write("birds/more", "x");
    let new = world.commit("birds");
    app(&world.source("birds", "birds", &new));
    assert!(world.ok(&["fetch"]).contains("was written with"));
    assert!(world.lock().contains(&new) && !world.lock().contains(&rev));
}

#[test]
fn packages_that_disagree_are_all_listed() {
    let world = World::new();
    let first = world.birds();
    world.write("birds/more", "x");
    let second = world.commit("birds");
    for (name, rev) in [("one", &first), ("two", &second)] {
        world.package(
            name,
            &format!("{GREET}{}", world.source("birds", "birds", rev)),
            "pub func f() -> Int { 1 }\n",
        );
    }
    let rest = "[dependencies]\none = { path = \"../one\" }\ntwo = { path = \"../two\" }\n";
    world.package("app", rest, "func main() {}\n");
    let one = format!("`one` was written with {first}");
    let two = format!("`two` was written with {second}");
    world.fails(&["fetch"], &[&one, &two, "choose one of these"]);
}

#[test]
fn a_workspace_and_its_tests_use_the_sources_at_the_root() {
    let world = World::new();
    let rev = world.birds();
    let source = world.source("birds", "birds", &rev);
    world.write(
        "app/finch.toml",
        &format!("[workspace]\nmembers = [\"tool\"]\n[workspace.dependencies]\ngreet = {{ from = \"birds\" }}\n{source}"),
    );
    let tool = "[dev-dependencies]\ngreet = { workspace = true }\n";
    world.package("app/tool", tool, "func main() {}\n");
    // `fetch` also looks at the packages that only tests use.
    world.ok(&["fetch"]);
    assert!(world.lock().contains(&rev));
    assert!(world.ok(&["tree", "--offline"]).contains("greet"));

    world.package("app/tool", &format!("{tool}{source}"), "func main() {}\n");
    world.fails(&["check"], &["is a member of the workspace", "move them"]);
}

#[test]
fn a_package_cannot_reach_out_of_its_repository() {
    let world = World::new();
    world.package("secret", "", "pub func f() -> Int { 1 }\n");
    let secret = world.path("secret").display().to_string();
    // From the store, `../..` is the folder `.finch`.
    for path in ["../secret", "../../../../secret", secret.as_str()] {
        let rest = format!("[dependencies]\nsecret = {{ path = \"{path}\" }}\n");
        world.package(
            "bad",
            &rest,
            "import secret\npub func g() -> Int { secret.f() }\n",
        );
        let rev = world.commit("bad");
        let source = world.source("bad", "bad", &rev);
        let rest = format!("[dependencies]\nbad = {{ from = \"bad\" }}\n{source}");
        world.package(
            "app",
            &rest,
            "import bad\nfunc main() { print(f\"{bad.g()}\") }\n",
        );
        world.fails(&["fetch"], &["leads out of its repository"]);
    }
    let members = format!("[workspace]\nmembers = [\"{secret}\"]\n");
    world.write("bad/finch.toml", &members);
    let rev = world.commit("bad");
    let source = world.source("bad", "bad", &rev);
    world.package(
        "app",
        &format!("[dependencies]\nsecret = {{ from = \"bad\" }}\n{source}"),
        "func main() {}\n",
    );
    world.fails(&["fetch"], &["leads out of its repository"]);
}

#[test]
fn the_search_for_a_workspace_ends_at_the_repository() {
    let world = World::new();
    // A workspace of the user, above the store.
    world.write(
        "home/finch.toml",
        "[workspace]\nmembers = []\n[workspace.dependencies]\nwords = { path = \"/\" }\n",
    );
    world.package(
        "lone",
        "[dependencies]\nwords = { workspace = true }\n",
        "pub func f() -> Int { 1 }\n",
    );
    let rev = world.commit("lone");
    let source = world.source("lone", "lone", &rev);
    world.package(
        "app",
        &format!("[dependencies]\nlone = {{ from = \"lone\" }}\n{source}"),
        "func main() {}\n",
    );
    world.fails(&["fetch"], &["no enclosing `[workspace]`"]);
    // Finch does not even read it.
    world.write("home/finch.toml", "this is no manifest");
    world.fails(&["fetch"], &["no enclosing `[workspace]`"]);
}

#[test]
fn what_is_left_out_is_said_and_links_are_not_followed() {
    let world = World::new();
    world.birds();
    std::os::unix::fs::symlink(
        "/etc/passwd",
        world.path("birds/crates/words/src/link.finch"),
    )
    .unwrap();
    world.write(
        "birds/big.bin",
        "version https://git-lfs.github.com/spec/v1\noid sha256:0\n",
    );
    // A checkout would change these bytes. The stored copy must not.
    world.write("birds/.gitattributes", "*.txt text eol=crlf ident\n");
    world.write("birds/a.txt", "one\n$Id$\n");
    std::os::unix::fs::symlink("a.txt", world.path("birds/b.txt")).unwrap();
    let rev = world.commit("birds");
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &rev)));
    let said = world.ok(&["fetch"]);
    assert!(
        said.matches(
            "warning: words: Finch does not copy these parts of the package: symbolic links (1)."
        )
        .count()
            == 1,
        "{said}"
    );
    // Nothing else in the repository matters to the project.
    assert!(!said.contains("LFS") && !said.contains("(2)"), "{said}");
    world.ok(&["check"]);
    let copy = world.path("home/.finch/sources").join(&world.stored()[0]);
    assert!(!copy.join("crates/words/src/link.finch").is_symlink());
    assert_eq!(
        fs::read_to_string(copy.join("a.txt")).unwrap(),
        "one\n$Id$\n"
    );
    assert!(
        fs::metadata(copy.join("a.txt"))
            .unwrap()
            .permissions()
            .readonly()
    );
}

#[test]
fn mistakes_in_the_manifest_are_explained() {
    let world = World::new();
    let rev = world.birds();
    let source = world.source("birds", "birds", &rev);
    let cases = [
        (GREET.to_owned(), "there is no `[sources.birds]`"),
        (
            GREET.to_owned() + &world.source("birds", "birds", "main"),
            "must be the full hash of a commit",
        ),
        (
            GREET.to_owned() + &source.replace("file://", ""),
            "must begin with",
        ),
        (
            GREET.to_owned() + &source + &world.source("same", "birds/", &rev),
            "one commit of each",
        ),
        (
            format!("[dependencies]\neagle = {{ from = \"birds\" }}\n{source}"),
            "`birds` has no package `eagle`",
        ),
        (
            GREET.replace("from", "path = \"x\", from") + &source,
            "both `path` and `from`",
        ),
        (
            GREET.replace("from", "workspace = true, from") + &source,
            "both `workspace = true` and `from`",
        ),
        (
            GREET.replace("from", "version = \"1\", from") + &source,
            "has no effect",
        ),
    ];
    for (rest, part) in cases {
        world.app(&rest);
        let output = world.finch(&["fetch"]);
        let text = text(&output);
        assert!(!output.status.success(), "{part}: {text}");
        assert!(
            text.to_lowercase().contains(&part.to_lowercase()),
            "{part}: {text}"
        );
    }
}

#[test]
fn builds_at_the_same_time_share_one_download() {
    let world = World::new();
    let rev = world.birds();
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &rev)));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| world.ok(&["fetch"]));
        }
    });
    assert_eq!(world.stored().len(), 1, "{:?}", world.stored());
    world.ok(&["check", "--offline"]);
}

/// Rust parts. A folder stands in for crates.io, so nothing here needs a network.
impl World {
    /// Publishes a crate whose `side` function returns `side`.
    fn publish(&self, name: &str, version: &str, side: u32) {
        let folder = format!("registry/{name}-{version}");
        self.write(
            &format!("{folder}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
        );
        let code = format!("pub fn side() -> i64 {{ {side} }}\n");
        self.write(&format!("{folder}/src/lib.rs"), &code);
        let hash = format!("{side:064x}");
        let sums = format!("{{\"files\":{{}},\"package\":\"{hash}\"}}");
        self.write(&format!("{folder}/.cargo-checksum.json"), &sums);
        let registry = self.path("registry");
        self.write(
            "cargo/config.toml",
            &format!(
                "[source.crates-io]\nreplace-with = \"test\"\n[source.test]\ndirectory = \"{}\"\n",
                registry.display()
            ),
        );
    }

    /// A package `name` with a Rust crate `part` that uses `dice` and leaves a
    /// file behind when Cargo builds it.
    fn native(&self, name: &str, dice: &str) {
        self.package(
            name,
            "[rust.part]\npath = \"part\"\nexports = \"*\"\n",
            "import part\npub func roll() -> Int { part.roll() }\n",
        );
        self.write(
            &format!("{name}/part/Cargo.toml"),
            &format!("[package]\nname = \"part\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndice = \"{dice}\"\n"),
        );
        self.write(
            &format!("{name}/part/src/lib.rs"),
            "pub fn roll() -> i64 { dice::side() }\n",
        );
        let ran = self.path("ran");
        self.write(
            &format!("{name}/part/build.rs"),
            &format!("fn main() {{ std::fs::write({ran:?}, \"\").unwrap(); }}\n"),
        );
    }

    /// The app with `native` from its repository. `allow` is a line of `[sources.native]`.
    fn roller(&self, rev: &str, allow: &str) {
        let source = self.source("native", "native", rev);
        self.package(
            "app",
            &format!("[dependencies]\nnative = {{ from = \"native\" }}\n{source}{allow}"),
            "import native\nfunc main() { print(f\"rolled {native.roll()}\") }\n",
        );
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.path(name)).unwrap();
    }
}

const ALLOW: &str = "rust = [\"native\"]\n";

#[test]
fn rust_code_from_a_repository_needs_permission_and_a_lock() {
    let world = World::new();
    world.publish("dice", "1.0.0", 1);
    world.native("native", "1");
    let rev = world.commit("native");

    let refused = [
        "`native` from `native` builds Rust code",
        "rust = [\"native\"]",
    ];
    for allow in ["", "rust = []\n", "rust = [\"other\"]\n"] {
        world.roller(&rev, allow);
        world.fails(&["fetch"], &refused);
    }
    world.roller(&rev, ALLOW);
    let said = world.ok(&["fetch"]);
    assert!(
        said.contains("Wrote finch.lock") && said.contains("Wrote finch-rust.lock"),
        "{said}"
    );
    // Permission belongs to `finch.toml`, so taking it away counts at once.
    world.roller(&rev, "");
    world.fails(&["check"], &refused);
    world.roller(&rev, ALLOW);
    // Fetching and checking run none of the code.
    world.ok(&["check", "--offline"]);
    assert!(!world.path("ran").exists());
    assert!(world.ok(&["run", "--offline"]).contains("rolled 1"));
    assert!(world.path("ran").exists());

    // A newer version of a crate changes nothing.
    world.publish("dice", "1.1.0", 2);
    world.ok(&["clean"]);
    assert!(world.ok(&["run"]).contains("rolled 1"));
    assert!(world.ok(&["fetch"]).contains("Unchanged finch-rust.lock"));

    // Without the lock there is no choice of crates to build with.
    let lock = fs::read_to_string(world.path("app/finch-rust.lock")).unwrap();
    world.remove("app/finch-rust.lock");
    world.fails(
        &["run"],
        &["there is no finch-rust.lock", "run `finch fetch`"],
    );
    world.write("app/finch-rust.lock", "version = 4\n");
    world.fails(
        &["run"],
        &["finch-rust.lock has no entry for the crate `dice`"],
    );
    // The same version with other contents is another crate.
    let hash = format!("{:064x}", 1);
    world.write(
        "app/finch-rust.lock",
        &lock.replace(&hash, &"ab".repeat(32)),
    );
    let output = world.finch(&["run"]);
    assert!(!output.status.success(), "{}", text(&output));
    world.remove("app/finch-rust.lock");
    world.ok(&["fetch"]);
    assert!(world.ok(&["run"]).contains("rolled 2"));
}

#[test]
fn a_rust_part_cannot_be_outside_of_the_repository() {
    let world = World::new();
    world.package(
        "native",
        "[rust.part]\npath = \"../part\"\nexports = \"*\"\n",
        "pub func roll() -> Int { 1 }\n",
    );
    let rev = world.commit("native");
    world.roller(&rev, ALLOW);
    world.fails(&["fetch"], &["leads out of its repository"]);
}

#[test]
fn packages_with_crates_of_the_same_name_share_one_lock() {
    let world = World::new();
    world.publish("dice", "1.0.0", 1);
    world.publish("dice", "1.5.0", 15);
    world.publish("dice", "2.0.0", 20);
    for (name, dice) in [("one", "=1.0.0"), ("two", "1"), ("three", "2")] {
        world.native(name, dice);
    }
    let rest = "[dependencies]\none = { path = \"../one\" }\ntwo = { path = \"../two\" }\nthree = { path = \"../three\" }\n";
    let code = "import one\nimport two\nimport three\nfunc main() { print(f\"{one.roll()} {two.roll()} {three.roll()}\") }\n";
    world.package("app", rest, code);
    // Local Rust code needs neither permission nor a lock. With one, it counts.
    world.ok(&["check"]);
    world.ok(&["fetch"]);
    let before = world.ok(&["run"]);
    assert!(
        before.contains("1 1 20"),
        "one version where it fits: {before}"
    );
    world.publish("dice", "2.1.0", 21);
    world.ok(&["clean"]);
    assert!(world.ok(&["run"]).contains("1 1 20"));
    world.native("three", "2.1");
    world.fails(
        &["run"],
        &["no entry for the crate `dice` 2.1.0", "Run `finch fetch`"],
    );
    world.ok(&["fetch"]);
    assert!(world.ok(&["run"]).contains("1 1 21"));
    // A package that needs a newer version takes the others along.
    world.native("one", "1");
    world.native("two", "1.5");
    world.ok(&["fetch"]);
    let after = world.ok(&["run"]);
    let lock = fs::read_to_string(world.path("app/finch-rust.lock")).unwrap();
    assert!(after.contains("15 15 21"), "{after}{lock}");
}

#[test]
fn a_crate_from_the_registry_is_locked_too() {
    let world = World::new();
    world.publish("dice", "1.0.0", 1);
    let rest = "[rust.dice]\ncrate = \"dice\"\nversion = \"1\"\nexports = \"*\"\n";
    world.package(
        "app",
        rest,
        "import dice\nfunc main() { print(f\"rolled {dice.side()}\") }\n",
    );
    world.ok(&["fetch"]);
    assert!(!world.path("app/finch.lock").exists());
    world.publish("dice", "1.1.0", 2);
    assert!(world.ok(&["run"]).contains("rolled 1"));
    // The lock goes when there is nothing left to lock.
    world.package("app", "", "func main() {}\n");
    assert!(world.ok(&["fetch"]).contains("Removed finch-rust.lock"));
}

impl World {
    fn manifest(&self) -> String {
        fs::read_to_string(self.path("app/finch.toml")).unwrap()
    }

    fn address(&self, folder: &str) -> String {
        format!("file://{}", self.path(folder).display())
    }
}

#[test]
fn add_and_update_write_what_was_asked() {
    let world = World::new();
    let first = world.birds();
    world.git("birds", &["tag", "-a", "v1", "-m", "x"]);
    world.app("# Why we need them:\n[dependencies] # keep\n");
    let before = world.manifest();
    let git = world.address("birds");

    // Nothing stays behind when something is wrong.
    let cases: [(&[&str], &str); 6] = [
        (
            &["add", "eagle", "--git", &git],
            "`birds` has no package `eagle`",
        ),
        (
            &["add", "greet", "--git", &git, "--tag", "v9"],
            "has no tag v9",
        ),
        (
            &["add", "greet", "--git", &git, "--branch", "v1"],
            "has no branch v1",
        ),
        (
            &["add", "greet", "--git", "https://me:hunter2@a.org/x"],
            "must not contain a password",
        ),
        (
            &["add", "greet", "--git", &git, "--rev", "main"],
            "must be the full hash",
        ),
        (&["add", "greet"], "--git <address>"),
    ];
    for (args, part) in cases {
        world.fails(args, &[part]);
        assert_eq!(world.manifest(), before, "{args:?}");
        assert!(!world.path("app/finch.lock").exists());
    }
    world.fails(&["add"], &["<package>"]);

    world.ok(&["add", "greet", "--git", &git, "--tag", "v1"]);
    let after = world.manifest();
    for part in [
        "# Why we need them:\n[dependencies] # keep\ngreet = { from = \"birds\" }\n",
        &format!("[sources.birds]\ngit = \"{git}\"\ntag = \"v1\"\n"),
    ] {
        assert!(after.contains(part), "no {part:?} in\n{after}");
    }
    world.ok(&["check", "--offline"]);
    // The project has one commit of it, so another package needs no address.
    world.ok(&["add", "words", "--dev"]);
    assert!(
        world
            .manifest()
            .contains("[dev-dependencies]\nwords = { from = \"birds\" }")
    );
    world.fails(&["add", "greet"], &["is in `[dependencies]` already"]);
    let args = ["add", "words", "--git", &git, "--tag", "v1"];
    world.fails(&args, &["use `finch update birds`"]);

    assert!(
        world
            .lock()
            .contains(&format!("tag = \"v1\"\nrev = \"{first}\"\n"))
    );
    world.write("birds/more", "x");
    let second = world.commit("birds");
    // A tag stays what it is.
    assert!(
        world
            .ok(&["update", "birds"])
            .contains("Unchanged birds at tag v1")
    );
    assert!(world.lock().contains(&first));

    // A branch moves when it is asked to, and only in the lock.
    let moved = world.ok(&["update", "birds", "--branch", "main"]);
    assert!(
        moved.contains("Updated birds from tag v1 to branch main"),
        "{moved}"
    );
    let after = world.manifest();
    assert!(
        after.contains(&format!("git = \"{git}\"\nbranch = \"main\"\n")),
        "{after}"
    );
    assert!(
        world
            .lock()
            .contains(&format!("branch = \"main\"\nrev = \"{second}\"\n"))
    );
    world.write("birds/still_more", "x");
    let third = world.commit("birds");
    world.ok(&["fetch"]);
    world.ok(&["check"]);
    assert!(
        world.lock().contains(&second),
        "a fetch or a build moved the branch"
    );
    let moved = world.ok(&["update", "birds"]);
    let line = format!("Updated birds from {} to {}", &second[..12], &third[..12]);
    assert!(moved.contains(&line), "{moved}");
    assert_eq!(world.manifest(), after);
    assert!(world.lock().contains(&third) && !world.lock().contains(&second));
    assert!(
        world
            .ok(&["update", "birds"])
            .contains("Unchanged birds at branch main")
    );

    // A commit follows the main branch.
    world.ok(&["update", "birds", "--rev", &first]);
    let after = world.manifest();
    assert!(after.contains(&format!("rev = \"{first}\"\n")) && !after.contains("branch"));
    assert!(
        world
            .ok(&["update", "birds"])
            .contains("Updated birds from")
    );
    assert!(world.manifest().contains(&third));
    assert!(world.lock().contains(&format!("\nrev = \"{third}\"\n")));
    world.fails(
        &["update", "bees"],
        &["there is no `[sources.bees]`", "birds"],
    );
}

#[test]
fn a_commit_that_no_branch_has_is_not_added() {
    let world = World::new();
    world.birds();
    // As in a fork: the objects are there, and no branch leads to them.
    world.git("birds", &["checkout", "-q", "-b", "fork"]);
    world.write("birds/evil", "x");
    let fork = world.commit("birds");
    world.git("birds", &["checkout", "-q", "main"]);
    world.git("birds", &["branch", "-D", "fork"]);
    world.app("");
    let git = world.address("birds");
    world.fails(
        &["add", "greet", "--git", &git, "--rev", &fork],
        &["no branch or tag of"],
    );
    assert!(!world.manifest().contains("sources"));
}

#[test]
fn add_brings_the_repositories_that_a_package_needs() {
    let world = World::new();
    let birds = world.birds();
    let source = world.source("feathered", "birds", &birds);
    let rest = format!("[dependencies]\ngreet = {{ from = \"feathered\" }}\n{source}");
    world.package(
        "song",
        &rest,
        "import greet\npub func song() -> String { greet.greet() }\n",
    );
    world.commit("song");
    let code = "import song\nfunc main() { print(song.song()) }\n";
    // A member of a workspace: the sources go to the root.
    world.write("app/finch.toml", "[workspace]\nmembers = [\"tool\"]\n");
    world.package("app/tool", "", code);
    let git = world.address("song");
    world.fails(
        &["add", "song", "--git", &git],
        &["workspace without a package"],
    );
    let output = world.run(
        env!("CARGO_BIN_EXE_finch"),
        "app/tool",
        &["add", "song", "--git", &git],
    );
    assert!(output.status.success(), "{}", text(&output));
    let root = world.manifest();
    assert!(
        root.contains("[sources.song]") && root.contains("[sources.feathered]"),
        "{root}"
    );
    assert!(
        root.contains(&format!("\"{birds}\" # used by song")),
        "{root}"
    );
    let tool = fs::read_to_string(world.path("app/tool/finch.toml")).unwrap();
    assert!(
        tool.contains("song = { from = \"song\" }") && !tool.contains("sources"),
        "{tool}"
    );
    world.ok(&["check", "--offline"]);
}

#[test]
fn adding_rust_code_leaves_the_permission_to_the_user() {
    let world = World::new();
    world.publish("dice", "1.0.0", 1);
    world.native("native", "1");
    world.commit("native");
    world.package(
        "app",
        "",
        "import native\nfunc main() { print(f\"rolled {native.roll()}\") }\n",
    );
    world.fails(
        &["add", "native", "--git", &world.address("native")],
        &["builds Rust code", "rust = [\"native\"]"],
    );
    let manifest = world.manifest();
    assert!(manifest.contains("[sources.native]"), "{manifest}");
    world.write(
        "app/finch.toml",
        &(manifest.trim_end().to_owned() + "\n" + ALLOW),
    );
    world.ok(&["fetch"]);
    // An update keeps the permission.
    world.write("native/more", "x");
    world.commit("native");
    world.ok(&["update", "native"]);
    assert!(world.ok(&["run", "--offline"]).contains("rolled 1"));
}

#[test]
fn a_local_folder_stands_in_for_a_repository() {
    let world = World::new();
    let rev = world.birds();
    world.app(&(GREET.to_owned() + &world.source("birds", "birds", &rev)));
    world.ok(&["fetch"]);
    let lock = world.lock();
    // Not committed, and still used.
    world.package(
        "birds/crates/words",
        "",
        "pub func word() -> String { \"chirp\" }\n",
    );
    assert!(world.ok(&["run"]).contains("tweet!"));
    world.write(
        "app/finch.local.toml",
        "[sources.birds]\npath = \"../birds\"\n",
    );
    let said = world.ok(&["run", "--offline"]);
    assert!(
        said.contains("chirp!") && said.contains("(finch.local.toml)"),
        "{said}"
    );
    assert!(
        world.ok(&["check"]).contains("(finch.local.toml)"),
        "each time"
    );
    world.ok(&["fetch"]);
    assert_eq!(world.lock(), lock);

    for (local, part) in [
        ("[sources.bees]\npath = \"../birds\"\n", "[sources.bees]"),
        ("[sources.birds]\npath = \"../bees\"\n", "../bees"),
        ("[source.birds]\npath = \"../birds\"\n", "finch.local.toml"),
    ] {
        world.write("app/finch.local.toml", local);
        world.fails(&["check"], &[part]);
    }
    world.remove("app/finch.local.toml");
    assert!(world.ok(&["run"]).contains("tweet!"));
}

#[test]
fn a_dependency_is_a_table_and_a_repository_has_a_manifest() {
    let world = World::new();
    world.birds();
    world.package(
        "app",
        "[dependencies]\nwords = [\"../birds/crates/words\"]\n",
        "func main() {}\n",
    );
    world.fails(&["check"], &["expected a table such as"]);
    world.write(
        "app/finch.toml",
        "[workspace]\n[workspace.dependencies]\nwords = [\"../birds\"]\n",
    );
    world.fails(&["check"], &["expected a table such as"]);

    world.write("empty/README", "x");
    world.commit("empty");
    world.app("");
    let args = ["add", "words", "--git", &world.address("empty")];
    world.fails(&args, &["the repository has no finch.toml in its root"]);
}

impl World {
    /// A repository with one package. Each release is a commit with its
    /// version in `finch.toml` and a tag.
    fn release(&self, name: &str, version: &str, code: &str) -> String {
        self.release_with(name, version, "", code)
    }

    fn release_with(&self, name: &str, version: &str, rest: &str, code: &str) -> String {
        self.package(name, "", code);
        let manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n{rest}");
        self.write(&format!("{name}/finch.toml"), &manifest);
        let rev = self.commit(name);
        self.git(name, &["tag", &format!("v{version}")]);
        rev
    }

    /// The lines of a library that uses `feathers` at a release.
    fn feathers(&self, version: &str) -> String {
        let git = self.address("feathers");
        format!(
            "[dependencies]\nfeathers = {{ from = \"feathers\" }}\n[sources.feathers]\ngit = \"{git}\"\nversion = \"{version}\"\n"
        )
    }
}

const PLUME: &str = "pub func plume() -> String { \"plume\" }\n";

#[test]
fn a_release_is_a_tag_and_update_takes_the_newest_that_fits() {
    let world = World::new();
    let first = world.release("feathers", "0.1.0", PLUME);
    let second = world.release("feathers", "0.2.0", &format!("{PLUME}// more\n"));
    world.release("feathers", "0.3.0-rc.1", &format!("{PLUME}// a test\n"));
    let third = world.release("feathers", "1.0.0", &format!("{PLUME}// stable\n"));
    let git = world.address("feathers");
    world.package(
        "app",
        "",
        "import feathers\nfunc main() { print(feathers.plume()) }\n",
    );

    world.ok(&["add", "feathers", "--git", &git, "--tag", "v0.1.0"]);
    let after = world.manifest();
    let entry = format!("[sources.feathers]\ngit = \"{git}\"\nversion = \"0.1.0\"\n");
    assert!(after.contains(&entry), "{after}");
    let locked = format!("version = \"0.1.0\"\nrev = \"{first}\"\n");
    assert!(world.lock().contains(&locked), "{}", world.lock());
    assert_eq!(
        world.ok(&["run", "--offline"]).lines().next(),
        Some("plume")
    );

    // Not the one for testing, and not one that may break the program.
    let moved = world.ok(&["update", "feathers"]);
    assert!(
        moved.contains("Updated feathers from 0.1.0 to 0.2.0"),
        "{moved}"
    );
    assert!(world.manifest().contains("version = \"0.2.0\"\n"));
    assert!(world.lock().contains(&second));
    assert!(
        world
            .ok(&["update", "feathers"])
            .contains("Unchanged feathers at 0.2.0")
    );
    world.ok(&["update", "feathers", "--tag", "v1.0.0"]);
    assert!(
        world
            .lock()
            .contains(&format!("version = \"1.0.0\"\nrev = \"{third}\"\n"))
    );

    // Whoever changes the line by hand has to fetch.
    let by_hand = world.manifest().replace("1.0.0", "0.2.0");
    world.write("app/finch.toml", &by_hand);
    world.fails(
        &["check"],
        &[
            "finch.lock has no entry for `feathers` at 0.2.0",
            "run `finch fetch`",
        ],
    );
    world.ok(&["fetch"]);
    world.ok(&["check", "--offline"]);

    // Without a choice, a new entry is the newest release.
    world.package("other", "", "func main() {}\n");
    let output = world.run(
        env!("CARGO_BIN_EXE_finch"),
        "other",
        &["add", "feathers", "--git", &git],
    );
    assert!(output.status.success(), "{}", text(&output));
    let other = fs::read_to_string(world.path("other/finch.toml")).unwrap();
    assert!(other.contains("version = \"1.0.0\"\n"), "{other}");
}

#[test]
fn a_moved_tag_stops_the_fetch() {
    let world = World::new();
    let first = world.release("feathers", "0.1.0", PLUME);
    let git = world.address("feathers");
    world.package(
        "app",
        "",
        "import feathers\nfunc main() { print(feathers.plume()) }\n",
    );
    world.ok(&["add", "feathers", "--git", &git]);
    world.ok(&["fetch"]);

    world.write(
        "feathers/src/lib.finch",
        "pub func plume() -> String { \"lead\" }\n",
    );
    let second = world.commit("feathers");
    world.git("feathers", &["tag", "-f", "v0.1.0"]);
    let was = format!(
        "the tag v0.1.0 of `feathers` was {} and is now {}",
        &first[..12],
        &second[..12]
    );
    world.fails(&["fetch"], &[&was, "do not delete finch.lock"]);
    world.fails(&["update", "feathers"], &[&was]);
    // The lock still names the files that were reviewed.
    assert!(world.lock().contains(&first) && !world.lock().contains(&second));
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume"));
}

#[test]
fn a_release_has_the_version_of_its_tag() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    // The tag says more than the manifest.
    world.git("feathers", &["tag", "v0.2.0"]);
    let git = world.address("feathers");
    world.package("app", "", "func main() {}\n");
    let before = world.manifest();
    world.fails(
        &["add", "feathers", "--git", &git],
        &[
            "the tag v0.2.0 of `feathers` is on a commit whose finch.toml says `version = \"0.1.0\"`",
            "name the commit with `rev`",
        ],
    );
    assert_eq!(world.manifest(), before);
    assert!(!world.path("app/finch.lock").exists());
    world.ok(&["add", "feathers", "--git", &git, "--tag", "v0.1.0"]);

    for (line, part) in [
        (
            "tag = \"v0.1.0\"",
            "is a release. Write `version = \"0.1.0\"`",
        ),
        ("version = \"0.1\"", "is not a version"),
        (
            "version = \"0.1.0\"\nbranch = \"main\"",
            "cannot both be given",
        ),
        ("branch = \"-x\"", "is not the name of a branch"),
        (
            "version = \"0.9.0\"",
            "has no release 0.9.0, which would be the tag v0.9.0",
        ),
    ] {
        let entry = format!(
            "[dependencies]\nfeathers = {{ from = \"feathers\" }}\n[sources.feathers]\ngit = \"{git}\"\n{line}\n"
        );
        world.package("app", &entry, "func main() {}\n");
        world.fails(&["fetch"], &[part]);
    }
}

const DOWN: &str = "pub func plume() -> String { \"plume\" }\npub func down() -> Int { 2 }\n";

#[test]
fn the_project_names_the_highest_release_that_a_library_needs() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    world.release("feathers", "0.2.0", DOWN);
    world.release("feathers", "1.0.0", &format!("{DOWN}// stable\n"));
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    world.release_with("sparrow", "1.0.0", &world.feathers("0.1.0"), sing);
    world.release_with("wren", "1.0.0", &world.feathers("0.1.0"), sing);
    let down = "import feathers\npub func sing() -> String { f\"{feathers.down()} down\" }\n";
    world.release_with("wren", "1.1.0", &world.feathers("0.2.0"), down);
    world.package(
        "app",
        "",
        "import sparrow\nimport wren\nfunc main() { print(sparrow.sing() + \", \" + wren.sing()) }\n",
    );

    world.ok(&["add", "sparrow", "--git", &world.address("sparrow")]);
    world.ok(&[
        "add",
        "wren",
        "--git",
        &world.address("wren"),
        "--tag",
        "v1.0.0",
    ]);
    let after = world.manifest();
    assert!(
        after.contains("version = \"0.1.0\" # used by sparrow\n"),
        "{after}"
    );
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume, plume"));

    // Looking changes nothing.
    let told = world.ok(&["update", "--check"]);
    for part in [
        "Newer wren from 1.0.0 to 1.1.0",
        "Newer feathers from 0.1.0 to 0.2.0. 1.0.0 may break the program, and `--breaking` takes it",
        "Unchanged sparrow at 1.0.0",
    ] {
        assert!(told.contains(part), "no {part:?} in\n{told}");
    }
    assert_eq!(world.manifest(), after);

    // The new wren needs more, and says so by its version of feathers.
    let told = world.ok(&["update", "wren"]);
    for part in [
        "Updated wren from 1.0.0 to 1.1.0",
        "Updated feathers from 0.1.0 to 0.2.0, which wren needs",
    ] {
        assert!(told.contains(part), "no {part:?} in\n{told}");
    }
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume, 2 down"));

    // By hand, the build stops and has the line to write.
    let raised = world.manifest();
    world.write("app/finch.toml", &raised.replace("0.2.0", "0.1.0"));
    let needs = "`wren` needs feathers 0.2.0 or later, and this project names 0.1.0";
    let help = "write `version = \"0.2.0\"` in [sources.feathers], or run `finch update feathers`";
    world.fails(&["fetch"], &[needs, help]);
    // The fetch wrote no lock for it, so a build asks for the fetch.
    world.fails(
        &["check"],
        &["finch.lock has no entry for `feathers` at 0.1.0"],
    );
    // Every repository at once.
    assert!(
        world
            .ok(&["update"])
            .contains("Updated feathers from 0.1.0 to 0.2.0")
    );
    assert_eq!(world.manifest(), raised);

    // A program has one copy, so a release that may break a library stops it.
    world.fails(
        &["update", "feathers", "--breaking"],
        &[
            "need releases of feathers that may break each other",
            "`wren` needs feathers 0.2.0",
            "`sparrow` needs feathers 0.1.0",
            "this project names feathers 1.0.0",
        ],
    );
    assert_eq!(world.manifest(), raised);
    world.fails(&["update", "--tag", "v1.0.0"], &["name the repository"]);
}

#[test]
fn two_libraries_bring_the_higher_release() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    world.release("feathers", "0.2.0", DOWN);
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    world.package("sparrow", &world.feathers("0.1.0"), sing);
    world.package("wren", &world.feathers("0.2.0"), sing);
    let rest =
        "[dependencies]\nsparrow = { path = \"../sparrow\" }\nwren = { path = \"../wren\" }\n";
    world.package(
        "app",
        rest,
        "import sparrow\nimport wren\nfunc main() { print(sparrow.sing() + wren.sing()) }\n",
    );
    // A fetch writes no finch.toml, so it lists both.
    world.fails(
        &["fetch"],
        &["which this project does not name", "choose one of these"],
    );
    let told = world.ok(&["update"]);
    assert!(told.contains("which wren uses"), "{told}");
    let after = world.manifest();
    assert!(
        after.contains("version = \"0.2.0\" # used by wren\n"),
        "{after}"
    );
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plumeplume"));
}

#[test]
fn the_lock_of_a_library_tells_of_a_moved_tag() {
    let world = World::new();
    let first = world.release("feathers", "0.1.0", PLUME);
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    world.package("sparrow", &world.feathers("0.1.0"), sing);
    let output = world.run(env!("CARGO_BIN_EXE_finch"), "sparrow", &["fetch"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(world.path("sparrow/finch.lock").exists());
    world.commit("sparrow");
    world.git("sparrow", &["tag", "v0.1.0"]);

    // Somebody moves the tag before this project has ever seen it.
    world.write(
        "feathers/src/lib.finch",
        "pub func plume() -> String { \"lead\" }\n",
    );
    let second = world.commit("feathers");
    world.git("feathers", &["tag", "-f", "v0.1.0"]);
    world.empty_store();
    world.package(
        "app",
        "",
        "import sparrow\nfunc main() { print(sparrow.sing()) }\n",
    );
    let before = world.manifest();
    let told = format!(
        "the tag v0.1.0 of `feathers` is {} here, and was {} when `sparrow` was published",
        &second[..12],
        &first[..12]
    );
    world.fails(
        &["add", "sparrow", "--git", &world.address("sparrow")],
        &[&told],
    );
    assert_eq!(world.manifest(), before);
    assert!(!world.path("app/finch.lock").exists());
}

#[test]
fn a_version_is_checked_and_a_workspace_has_one() {
    let world = World::new();
    world.package("app", "", "func main() {}\n");
    let manifest = world.manifest();
    world.write("app/finch.toml", &manifest.replace("0.1.0", "banana"));
    world.fails(&["check"], &["`banana` is not a version", "as in `0.3.1`"]);
    world.write(
        "app/finch.toml",
        &manifest.replace("version = \"0.1.0\"\n", ""),
    );
    world.fails(&["check"], &["`[package]` needs a `version`"]);

    let members = "[workspace]\nmembers = [\"one\", \"two\"]\nversion = \"0.4.0\"\n";
    world.write("app/finch.toml", members);
    world.write("app/one/finch.toml", "[package]\nname = \"one\"\n");
    world.write("app/one/src/lib.finch", "pub func f() -> Int { 1 }\n");
    world.write(
        "app/two/finch.toml",
        "[package]\nname = \"two\"\nversion = \"0.4.0\"\n",
    );
    world.write("app/two/src/lib.finch", "pub func f() -> Int { 2 }\n");
    let tree = world.ok(&["tree"]);
    assert!(
        tree.contains("one v0.4.0") && tree.contains("two v0.4.0"),
        "{tree}"
    );
    world.write(
        "app/two/finch.toml",
        "[package]\nname = \"two\"\nversion = \"0.5.0\"\n",
    );
    world.fails(
        &["check"],
        &[
            "differs from `version = \"0.4.0\"` of the workspace",
            "Remove this line",
        ],
    );
    world.write("app/finch.toml", &members.replace("0.4.0", "four"));
    world.fails(&["check"], &["`four` is not a version"]);
}

impl World {
    #[track_caller]
    fn ok_in(&self, folder: &str, args: &[&str]) -> String {
        let output = self.run(env!("CARGO_BIN_EXE_finch"), folder, args);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }

    #[track_caller]
    fn fails_in(&self, folder: &str, args: &[&str], parts: &[&str]) {
        let output = self.run(env!("CARGO_BIN_EXE_finch"), folder, args);
        let text = text(&output);
        assert!(!output.status.success(), "{args:?}: {text}");
        for part in parts {
            assert!(text.contains(part), "{args:?}: no {part:?} in\n{text}");
        }
    }

    fn set_version(&self, folder: &str, version: &str, rest: &str) {
        let manifest = format!("[package]\nname = \"{folder}\"\nversion = \"{version}\"\n{rest}");
        self.write(&format!("{folder}/finch.toml"), &manifest);
    }
}

#[test]
fn publish_checks_the_commit_and_makes_the_tag() {
    let world = World::new();
    world.package("feathers", "", PLUME);
    world.write(
        "feathers/.gitignore",
        "target/\n.finch-cache/\nsrc/more.finch\n",
    );
    let first = world.commit("feathers");
    let tags = || world.git("feathers", &["tag", "--list"]);

    // Looking makes no tag.
    let told = world.ok_in("feathers", &["publish", "--check"]);
    assert!(
        told.contains("Checked 0.1.0. `finch publish` makes the tag v0.1.0"),
        "{told}"
    );
    assert_eq!(tags(), "");

    world.write("feathers/notes", "x");
    world.fails_in(
        "feathers",
        &["publish"],
        &["changes that are not committed", "?? notes"],
    );
    fs::remove_file(world.path("feathers/notes")).unwrap();

    let told = world.ok_in("feathers", &["publish"]);
    assert!(
        told.contains("Tagged v0.1.0") && told.contains("can use 0.1.0"),
        "{told}"
    );
    assert_eq!(tags(), "v0.1.0");
    assert_eq!(
        world.git("feathers", &["rev-parse", "v0.1.0^{commit}"]),
        first
    );
    assert_eq!(world.git("feathers", &["cat-file", "-t", "v0.1.0"]), "tag");
    // A user gets it by its version.
    world.package(
        "app",
        "",
        "import feathers\nfunc main() { print(feathers.plume()) }\n",
    );
    world.ok(&["add", "feathers", "--git", &world.address("feathers")]);
    assert!(world.manifest().contains("version = \"0.1.0\"\n"));

    // A release is never changed, and the next one is higher.
    world.fails_in(
        "feathers",
        &["publish"],
        &["the tag v0.1.0 exists in this repository"],
    );
    world.set_version("feathers", "0.0.9", "");
    world.commit("feathers");
    let lower = "0.0.9 is not higher than 0.1.0, a release that this commit comes after";
    world.fails_in("feathers", &["publish"], &[lower]);
    world.set_version("feathers", "banana", "");
    world.commit("feathers");
    world.fails_in("feathers", &["publish"], &["`banana` is not a version"]);

    // What a user would not get is an error here.
    world.set_version("feathers", "0.2.0", "");
    std::os::unix::fs::symlink("lib.finch", world.path("feathers/src/link.finch")).unwrap();
    world.commit("feathers");
    world.fails_in(
        "feathers",
        &["publish"],
        &["does not copy for the users of a library: src/link.finch (a symbolic link)"],
    );
    // A link that no package is made of is only said.
    fs::rename(
        world.path("feathers/src/link.finch"),
        world.path("feathers/AGENTS.md"),
    )
    .unwrap();
    world.commit("feathers");
    let told = world.ok_in("feathers", &["publish", "--check"]);
    let said = "note: users of this release do not get AGENTS.md (a symbolic link)";
    assert!(told.contains(said), "{told}");
    fs::remove_file(world.path("feathers/AGENTS.md")).unwrap();
    // A folder beside the repository is not in a release.
    world.set_version(
        "feathers",
        "0.2.0",
        "[rust.elsewhere]\npath = \"../elsewhere\"\nexports = []\n",
    );
    world.commit("feathers");
    world.fails_in(
        "feathers",
        &["publish"],
        &["finch.toml: the path `../elsewhere` leads out of its repository"],
    );
    world.set_version("feathers", "0.2.0", "");
    // It builds here, with a file that git ignores.
    world.write("feathers/src/more.finch", "pub func more() -> Int { 1 }\n");
    world.write(
        "feathers/src/lib.finch",
        &format!("{PLUME}pub func both() -> Int {{ more() }}\n"),
    );
    world.commit("feathers");
    world.ok_in("feathers", &["check"]);
    world.fails_in(
        "feathers",
        &["publish"],
        &["`finch build` fails for the files of the commit, as a user gets them"],
    );
    assert_eq!(tags(), "v0.1.0");
}

#[test]
fn a_published_library_names_no_branch_and_push_sends_the_tag() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    let git = world.address("feathers");
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    let rest = format!(
        "[dependencies]\nfeathers = {{ from = \"feathers\" }}\n[sources.feathers]\ngit = \"{git}\"\nbranch = \"main\"\n"
    );
    world.package("sparrow", &rest, sing);
    world.write("sparrow/.gitignore", "target/\n.finch-cache/\n");
    world.ok_in("sparrow", &["fetch"]);
    world.ok_in("sparrow", &["check"]);
    world.commit("sparrow");
    world.fails_in(
        "sparrow",
        &["publish"],
        &[
            "`[sources.feathers]` names the branch main, which is another commit for each user",
            "Write version = \"0.1.0\" in its place",
        ],
    );
    let manifest = fs::read_to_string(world.path("sparrow/finch.toml")).unwrap();
    world.write(
        "sparrow/finch.toml",
        &manifest.replace("branch = \"main\"", "version = \"0.1.0\""),
    );
    world.commit("sparrow");
    world.fails_in(
        "sparrow",
        &["publish"],
        &["finch.lock has no entry for `feathers` at 0.1.0"],
    );
    world.ok_in("sparrow", &["fetch"]);
    world.commit("sparrow");

    world.fails_in("sparrow", &["publish", "--push"], &["no remote `origin`"]);
    world.git(".", &["init", "-q", "--bare", "origin.git"]);
    let origin = world.address("origin.git");
    world.git("sparrow", &["remote", "add", "origin", &origin]);
    world.git("sparrow", &["push", "-q", "origin", "main"]);
    let told = world.ok_in("sparrow", &["publish", "--push"]);
    assert!(told.contains("Pushed v0.1.0 to `origin`"), "{told}");
    assert!(
        world
            .git("sparrow", &["ls-remote", "--tags", "origin"])
            .contains("refs/tags/v0.1.0")
    );
    // The same version from another clone is taken.
    world.git("sparrow", &["tag", "-d", "v0.1.0"]);
    world.fails_in(
        "sparrow",
        &["publish"],
        &["the tag v0.1.0 exists at `origin`"],
    );
    world.fails_in(
        "sparrow",
        &["publish", "--check", "--push"],
        &["nothing to push"],
    );
}

#[test]
fn a_withdrawn_release_is_not_chosen_again() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    world.release("feathers", "0.2.0", &format!("{PLUME}// a mistake\n"));
    let taken_back = "[release]\nwithdrawn = [\"0.2.0\"] # it lost data\n";
    world.release_with("feathers", "1.0.0", taken_back, PLUME);
    let git = world.address("feathers");
    world.package(
        "app",
        "",
        "import feathers\nfunc main() { print(feathers.plume()) }\n",
    );
    world.ok(&["add", "feathers", "--git", &git, "--tag", "v0.1.0"]);
    assert!(
        world
            .ok(&["update"])
            .contains("Unchanged feathers at 0.1.0. 1.0.0 may break")
    );
    // Whoever has it keeps it, and is told.
    world.ok(&["update", "feathers", "--tag", "v0.2.0"]);
    let told = world.ok(&["update", "--check"]);
    assert!(
        told.contains("warning: the authors of feathers have withdrawn 0.2.0"),
        "{told}"
    );
    world.ok(&["check"]);
    world.set_version("app", "0.1.0", "[release]\nwithdrawn = [\"soon\"]\n");
    world.fails(
        &["check"],
        &["`withdrawn` in `[release]`: `soon` is not a version"],
    );
}

#[test]
fn publish_compares_the_public_declarations_with_the_release_before() {
    let world = World::new();
    let plume = "pub func plume() -> String { \"soft\" }\n";
    let down = "pub func down(warm: Bool) -> Int { 1 }\n";
    world.package("feathers", "", &format!("{plume}{down}"));
    world.write("feathers/.gitignore", "target/\n.finch-cache/\n");
    world.commit("feathers");
    // The first release has nothing before it.
    assert!(!world.ok_in("feathers", &["publish"]).contains("Compared"));

    // Before 1.0 a version promises nothing, and the changes are only said.
    let thick = "pub func down(warm: Bool, thick: Int = 1) -> Int { thick }\n";
    let eggs = "pub func eggs() -> [Int] { [1] }\n";
    world.set_version("feathers", "0.1.1", "");
    world.write("feathers/src/lib.finch", &format!("{thick}{eggs}"));
    world.commit("feathers");
    let told = world.ok_in("feathers", &["publish"]);
    for part in [
        "Compared 0.1.1 with 0.1.0\n",
        "     removed feathers.plume()  func plume() -> String\n",
        "       added feathers.down(warm:) thick:  thick: Int = ...\n",
        "       added feathers.eggs()  func eggs() -> [Int]\n",
        "note: a release before 1.0 promises nothing, so 0.1.1 may follow 0.1.0",
        "Tagged v0.1.1",
    ] {
        assert!(told.contains(part), "no {part:?} in\n{told}");
    }
    assert!(
        !told.contains("changed") && !told.contains("warning:"),
        "{told}"
    );

    world.set_version("feathers", "1.0.0", "");
    world.commit("feathers");
    let told = world.ok_in("feathers", &["publish"]);
    let same = "Compared 1.0.0 with 0.1.1: the public declarations are the same";
    assert!(told.contains(same), "{told}");

    // From 1.0 on the version has to fit. For now this is a warning.
    let other = "pub func down(warm: Bool, thick: Int = 1) -> String { \"\" }\n";
    world.set_version("feathers", "1.0.1", "");
    world.write("feathers/src/lib.finch", other);
    world.commit("feathers");
    let told = world.ok_in("feathers", &["publish", "--check"]);
    for part in [
        "     removed feathers.eggs()  func eggs() -> [Int]\n",
        "     changed feathers.down(warm:)  func down(warm: Bool) -> String\n         was func down(warm: Bool) -> Int\n",
        "warning: 1.0.1 removes `func eggs() -> [Int]`, which 1.0.0 had, and one more declaration is removed or changed\n",
        "a release that can break its users is 2.0.0",
        "the next release of Finch refuses to publish this",
    ] {
        assert!(told.contains(part), "no {part:?} in\n{told}");
    }
    world.write("feathers/src/lib.finch", &format!("{thick}{eggs}{plume}"));
    world.commit("feathers");
    let told = world.ok_in("feathers", &["publish", "--check"]);
    let adds = "warning: 1.0.1 adds `func plume() -> String`, which 1.0.0 did not have\n  = help: write 1.1.0 in finch.toml";
    assert!(told.contains(adds), "{told}");
}

/// What a check writes for `finch publish` to compare: a change that cannot
/// break a user adds a line, and any other removes or changes one.
#[test]
fn a_check_lists_the_public_declarations_of_a_library() {
    let world = World::new();
    let source = r#"
pub struct Quill: Equatable {
    pub let length: Int
    pub let colour: String = "grey"
    let hidden: Int = 0
}

pub enum Bird {
    case wren
    case heron(legs: Int)
}

pub trait Sings {
    func song() -> String
    func twice() -> String { self.song() + self.song() }
}

impl Sings for Quill {
    func song() -> String { "scratch" }
}

impl Quill {
    pub func longer(by more: Int, times: Int = 1) -> Quill {
        self.copy(length: self.length + more * times)
    }
    func secret() -> Int { self.hidden }
    pub static func short() -> Quill { Quill(length: 1) }
}

pub let limit: Int = 4
pub func plume<T: Sings>(_ bird: T, loud: Bool) -> String { bird.song() }
pub func hop(_ times: Int = 1) -> Int { times }
func helper() -> Int { 1 }
pub typealias Pen = Quill
"#;
    world.package("feathers", "", source);
    world.write(
        "feathers/src/inner/nest.finch",
        "pub func eggs() -> [Int] { [1, 2] }\n",
    );
    world.ok_in("feathers", &["check"]);
    let meta = fs::read_to_string(world.path("feathers/target/debug/deps/check/feathers.meta"));
    let meta: serde_json::Value = serde_json::from_str(&meta.unwrap()).unwrap();
    let listed: Vec<String> = meta["api"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, text)| format!("{name} = {}", text.as_str().unwrap()))
        .collect();
    let expected = [
        "feathers.Bird = enum Bird { wren, heron }",
        "feathers.Bird.heron = case heron(legs: Int)",
        "feathers.Bird.wren = case wren",
        "feathers.Bird: Send = Bird can be shared with other tasks",
        "feathers.Pen = typealias Pen = Quill",
        "feathers.Quill = struct Quill",
        "feathers.Quill.colour = let colour: String",
        "feathers.Quill.init(length:) = init(length: Int) -> Quill",
        "feathers.Quill.length = let length: Int",
        "feathers.Quill.longer(by:) = func longer(by: Int) -> Quill",
        "feathers.Quill.longer(by:) times: = times: Int = ...",
        "feathers.Quill.short() = static func short() -> Quill",
        "feathers.Quill: Send = Quill can be shared with other tasks",
        "feathers.Sings = trait Sings { func song() }",
        "feathers.Sings.song() = func song() -> String",
        "feathers.Sings.twice() = func twice() -> String",
        "feathers.hop() = func hop() -> Int",
        "feathers.hop() argument 1 = _: Int = ...",
        "feathers.inner.eggs() = func eggs() -> [Int]",
        "feathers.limit = let limit: Int",
        "feathers.plume(_:loud:) = func plume<T: Sings>(_: T, loud: Bool) -> String",
        "feathers: impl Equatable for Quill = impl Equatable for Quill",
        "feathers: impl Sings for Quill = impl Sings for Quill",
    ];
    assert_eq!(listed, expected);
}

#[test]
fn a_fork_stands_for_the_repository_that_libraries_name() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    let mended = "pub func plume() -> String { \"mended\" }\n";
    world.package("forks/feathers", "", mended);
    world.commit("forks/feathers");
    let (git, fork) = (world.address("feathers"), world.address("forks/feathers"));
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    world.package("sparrow", &world.feathers("0.1.0"), sing);
    let sparrow = "[dependencies]\nsparrow = { path = \"../sparrow\" }\n";
    let stands =
        format!("[sources.mended]\ngit = \"{fork}\"\nbranch = \"main\"\nreplaces = \"{git}\"\n");
    let main = "import sparrow\nfunc main() { print(sparrow.sing()) }\n";
    world.package("app", &format!("{sparrow}{stands}"), main);
    let told = world.ok(&["fetch"]);
    let note = "`sparrow` was written with feathers at 0.1.0, and this project uses branch main";
    assert!(told.contains(note), "{told}");
    assert_eq!(world.ok(&["run"]).lines().next(), Some("mended"));
    let lock = world.lock();
    assert!(
        lock.contains(&fork) && !lock.contains(&format!("\"{git}\"")),
        "{lock}"
    );

    // The repository and what stands for it cannot both be named.
    let both =
        format!("{sparrow}{stands}[sources.feathers]\ngit = \"{git}\"\nversion = \"0.1.0\"\n");
    world.package("app", &both, main);
    world.fails(
        &["check"],
        &[
            "`[sources.mended]` replaces",
            "change `git` in `[sources.feathers]` to the fork and put `replaces",
        ],
    );
    let itself = stands.replace(&git, &fork);
    world.package("app", &format!("{sparrow}{itself}"), main);
    world.fails(&["check"], &["`replaces` names the repository itself"]);
    let plain = stands.replace(&format!("replaces = \"{git}\""), "replaces = \"feathers\"");
    world.package("app", &format!("{sparrow}{plain}"), main);
    world.fails(
        &["check"],
        &["`replaces = \"feathers\"` must begin with `https://`"],
    );

    // In a library it would mean nothing to its users.
    let rest = world.feathers("0.1.0").replace(&git, &fork) + &format!("replaces = \"{git}\"\n");
    world.package(
        "wren",
        &rest.replace("version = \"0.1.0\"", "branch = \"main\""),
        sing,
    );
    world.commit("wren");
    world.fails_in(
        "wren",
        &["publish", "--check"],
        &["`[sources.feathers]` has `replaces`, which counts only in the project that is built"],
    );
}

#[test]
fn a_vendored_copy_builds_without_the_store_and_is_checked() {
    let world = World::new();
    world.package("feathers", "", PLUME);
    // The hash also covers a link, which no copy has as a file.
    std::os::unix::fs::symlink("finch.toml", world.path("feathers/notes")).unwrap();
    world.commit("feathers");
    world.git("feathers", &["tag", "v0.1.0"]);
    let main = "import feathers\nfunc main() { print(feathers.plume()) }\n";
    world.package("app", "", main);
    world.ok(&["add", "feathers", "--git", &world.address("feathers")]);

    let told = world.ok(&["vendor"]);
    let lock = world.lock();
    let sha256 = lock
        .split("sha256 = \"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let copy = format!("app/vendor/{sha256}");
    assert!(
        told.contains(&format!("Vendored feathers in vendor/{sha256} (2 files)")),
        "{told}"
    );
    assert!(world.path(&format!("{copy}.left-out")).is_file());
    assert!(!world.path(&copy).join("notes").exists());

    // Nothing else is needed now, and nothing is downloaded.
    world.empty_store();
    assert_eq!(
        world.ok(&["run", "--offline"]).lines().next(),
        Some("plume")
    );
    let told = world.ok(&["vendor"]);
    assert!(
        told.contains("Unchanged feathers in vendor/") && !told.contains("Fetching"),
        "{told}"
    );
    assert!(world.stored().is_empty());

    // A changed byte stops the build, and so does a file too many.
    let wrong = ["does not have the files that finch.lock names for `feathers`"];
    let lib = world.path(&copy).join("src/lib.finch");
    let mut writable = fs::metadata(&lib).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    fs::set_permissions(&lib, writable).unwrap();
    fs::write(&lib, PLUME.replace("plume\"", "lead\"")).unwrap();
    world.fails(&["check"], &wrong);
    let told = world.ok(&["vendor"]);
    assert!(
        told.contains("Fetching feathers") && told.contains("Vendored feathers"),
        "{told}"
    );
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume"));
    world.write(&format!("{copy}/src/more.finch"), "");
    world.fails(&["check"], &wrong);
    fs::remove_file(world.path(&copy).join("src/more.finch")).unwrap();
    world.ok(&["check"]);
    fs::remove_file(world.path(&format!("{copy}.left-out"))).unwrap();
    world.fails(&["check"], &wrong);

    // The copy of a release that the lock names no more goes away.
    world.write(
        "feathers/finch.toml",
        "[package]\nname = \"feathers\"\nversion = \"0.1.1\"\n",
    );
    world.commit("feathers");
    world.git("feathers", &["tag", "v0.1.1"]);
    world.ok(&["update"]);
    world.write("app/vendor/README", "ours");
    let told = world.ok(&["vendor"]);
    let gone = format!("Removed vendor/{sha256}, which finch.lock names no more");
    assert!(
        told.contains(&gone) && told.contains("Vendored feathers"),
        "{told}"
    );
    let left: Vec<_> = fs::read_dir(world.path("app/vendor")).unwrap().collect();
    assert_eq!(left.len(), 3, "{left:?}");
    assert_eq!(
        world.ok(&["run", "--offline"]).lines().next(),
        Some("plume")
    );
}

impl World {
    /// Packs a tag of a repository as `git archive` does, and answers with
    /// the address of the file.
    fn archive(&self, folder: &str, tag: &str) -> String {
        let name = format!("{folder}-{tag}.tar.gz");
        let prefix = format!("--prefix={folder}-{tag}/");
        let output = format!("--output={}", self.path(&name).display());
        self.git(
            folder,
            &["archive", "--format=tar.gz", &prefix, &output, tag],
        );
        format!("file://{}", self.path(&name).display())
    }
}

#[test]
fn an_archive_is_a_source_with_the_hash_of_its_files() {
    let world = World::new();
    world.package("feathers", "", PLUME);
    std::os::unix::fs::symlink("finch.toml", world.path("feathers/notes")).unwrap();
    let rev = world.commit("feathers");
    world.git("feathers", &["tag", "v0.1.0"]);
    let url = world.archive("feathers", "v0.1.0");
    let main = "import feathers\nfunc main() { print(feathers.plume()) }\n";
    world.package("app", "", main);

    let told = world.ok(&["add", "feathers", "--url", &url]);
    assert!(
        told.contains(&format!("Fetching feathers ({url})\n")),
        "{told}"
    );
    let entry = format!("[sources.feathers]\nurl = \"{url}\"\n");
    assert!(world.manifest().ends_with(&entry), "{}", world.manifest());
    let lock = world.lock();
    let sha256 = lock
        .split("sha256 = \"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert_eq!(lock.lines().count(), 5, "{lock}");
    assert!(
        lock.contains(&format!("[[source]]\nurl = \"{url}\"\nsha256 = \"")),
        "{lock}"
    );
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume"));
    // Without its one top folder, and without the link.
    let copy = world.path("home/.finch/sources").join(sha256);
    assert!(copy.join("finch.toml").is_file() && !copy.join("notes").exists());

    // The commit has the same files, and so the same hash.
    let git = world.source("feathers", "feathers", &rev);
    world.package(
        "other",
        &format!("[dependencies]\nfeathers = {{ from = \"feathers\" }}\n{git}"),
        main,
    );
    world.ok_in("other", &["fetch"]);
    let other = fs::read_to_string(world.path("other/finch.lock")).unwrap();
    assert!(other.contains(sha256), "{other}\n{lock}");

    // An archive is exact.
    let told = world.ok(&["update"]);
    assert!(
        told.contains("Unchanged feathers: an archive is exact"),
        "{told}"
    );
    world.fails(
        &["update", "feathers", "--tag", "v0.1.0"],
        &["`feathers` is an archive"],
    );
    // Other bytes at the same address are not what was locked.
    world.write(
        "feathers/src/lib.finch",
        "pub func plume() -> String { \"lead\" }\n",
    );
    world.commit("feathers");
    world.git("feathers", &["tag", "-f", "v0.1.0"]);
    world.archive("feathers", "v0.1.0");
    world.empty_store();
    world.fails(
        &["fetch"],
        &["are not those that finch.lock was written for"],
    );
    assert!(world.stored().is_empty());
}

#[test]
fn an_archive_stands_for_a_repository_and_its_mistakes_are_explained() {
    let world = World::new();
    world.release("feathers", "0.1.0", PLUME);
    world.release("feathers", "0.2.0", DOWN);
    let (old, new) = (
        world.archive("feathers", "v0.1.0"),
        world.archive("feathers", "v0.2.0"),
    );
    let git = world.address("feathers");
    let sing = "import feathers\npub func sing() -> String { feathers.plume() }\n";
    world.package("sparrow", &world.feathers("0.2.0"), sing);
    let main = "import sparrow\nfunc main() { print(sparrow.sing()) }\n";
    let rest = |url: &str| {
        format!(
            "[dependencies]\nsparrow = {{ path = \"../sparrow\" }}\n[sources.feathers]\nurl = \"{url}\"\nreplaces = \"{git}\"\n"
        )
    };
    // The version in the archive is checked against what a library needs.
    world.package("app", &rest(&old), main);
    world.fails(
        &["fetch"],
        &["`sparrow` needs feathers 0.2.0 or a later release that fits it, and the archive that this project names has 0.1.0"],
    );
    world.package("app", &rest(&new), main);
    world.ok(&["fetch"]);
    assert_eq!(world.ok(&["run"]).lines().next(), Some("plume"));

    let entry = |lines: &str| format!("[sources.feathers]\n{lines}");
    for (lines, said) in [
        (
            "url = \"http://example.org/a.tar.gz\"\n",
            "must begin with `https://` or `file://`",
        ),
        (
            "url = \"https://example.org/a.zip\"\n",
            "must end with `.tar.gz`",
        ),
        (
            "url = \"https://example.org/a.tar.gz\"\nrev = \"abc\"\n",
            "`url` and `rev` cannot both be given",
        ),
        (
            "url = \"https://example.org/a.tar.gz\"\ngit = \"https://example.org/a\"\n",
            "`git` and `url` cannot both be given",
        ),
        (
            "replaces = \"https://example.org/a\"\n",
            "a source needs `git`",
        ),
    ] {
        world.package("app", &entry(lines), main);
        world.fails(&["check"], &[said]);
    }
    // What is not an archive says so.
    world.write("not.tar.gz", "plain text");
    let wrong = format!("url = \"file://{}\"\n", world.path("not.tar.gz").display());
    world.package("app", &entry(&wrong), "import feathers\nfunc main() {}\n");
    fs::write(
        world.path("app/finch.toml"),
        fs::read_to_string(world.path("app/finch.toml")).unwrap()
            + "[dependencies]\nfeathers = { from = \"feathers\" }\n",
    )
    .unwrap();
    world.fails(&["fetch"], &["cannot use file://", "not.tar.gz"]);
    // An archive without a package names what it has.
    world.write("loose/README", "x");
    world.write("loose/src/a.txt", "x");
    let tar = world.path("loose.tar.gz");
    let packed = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("czf")
        .arg(&tar)
        .args(["-C", world.path("").to_str().unwrap(), "loose"])
        .status()
        .unwrap();
    assert!(packed.success());
    let loose = format!(
        "url = \"file://{}\"\n[dependencies]\nfeathers = {{ from = \"feathers\" }}\n",
        tar.display()
    );
    world.package("app", &entry(&loose), "import feathers\nfunc main() {}\n");
    world.fails(
        &["fetch"],
        &[
            "has no finch.toml at its top",
            "at its top it has: README, src",
        ],
    );
}
