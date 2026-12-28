//! `[files]` in a manifest: what goes into a program, what the build says about it, and
//! how the program reads it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

/// Whether `finch ARGS` succeeded, and everything that it printed.
fn finch(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_finch"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run finch");
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

fn succeeds(dir: &Path, args: &[&str]) -> String {
    let (ok, text) = finch(dir, args);
    assert!(ok, "{args:?}: {text}");
    text
}

fn write(root: &Path, path: &str, text: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// What the build says, without the lines about compiling.
fn packing(text: &str) -> Vec<&str> {
    let of_files = |line: &&str| {
        ["Packing", "new:", "left out:"]
            .iter()
            .any(|w| line.contains(w))
    };
    text.lines().map(str::trim).filter(of_files).collect()
}

/// Run a program from an empty folder, where nothing but itself can help it.
fn run(program: &Path) -> String {
    let away = TempDir::new().unwrap();
    let out = Command::new(program).current_dir(&away).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

const MANIFEST: &str =
    "[package]\nname = \"birds\"\nversion = \"0.1.0\"\n\n[files]\npages = \"public\"\n";
const MAIN: &str = "import birds.pages
import fs

func main() -> Result<Void, fs.FsError> {
    print(pages.root().readString(\"style.css\")?)
    return .ok(())
}
";

fn birds() -> TempDir {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "finch.toml", MANIFEST);
    write(tmp.path(), "src/main.finch", MAIN);
    write(tmp.path(), "public/style.css", "body {}");
    write(tmp.path(), "public/images/robin.png", "png");
    tmp
}

#[test]
fn a_changed_file_only_links_and_new_files_are_named() {
    let tmp = birds();
    let root = tmp.path();
    write(root, "public/.DS_Store", "x");
    write(root, "public/.git/config", "x");
    let program = root.join("target/debug/birds");

    let first = succeeds(root, &["build"]);
    assert!(first.contains("Compiling birds"), "{first}");
    assert_eq!(
        packing(&first),
        [
            "Packing birds.pages from public: 2 files, 10 bytes",
            "new: images/robin.png",
            "new: style.css",
            "left out: .DS_Store",
            "left out: .git",
        ]
    );
    assert_eq!(run(&program), "body {}\n");
    assert_eq!(packing(&succeeds(root, &["build"])), Vec::<&str>::new());

    // Another content, then another file, then one file less.
    write(root, "public/style.css", "body { color: red }");
    let changed = succeeds(root, &["build"]);
    assert!(
        changed.contains("Linking birds") && !changed.contains("Compiling"),
        "{changed}"
    );
    assert!(!changed.contains("new:"), "{changed}");
    assert_eq!(run(&program), "body { color: red }\n");
    write(root, "public/config.json", "{}");
    let added = succeeds(root, &["build"]);
    assert!(added.contains("Linking birds"), "{added}");
    assert!(packing(&added).contains(&"new: config.json"), "{added}");
    assert!(!added.contains("new: style.css"), "{added}");
    fs::remove_file(root.join("public/config.json")).unwrap();
    assert!(succeeds(root, &["build"]).contains(": 2 files, 22 bytes"));

    // Changed code compiles, and what was packed before is not new.
    write(
        root,
        "src/main.finch",
        MAIN.replace("print(", "print(1)\n    print("),
    );
    let compiled = succeeds(root, &["build"]);
    assert!(
        compiled.contains("Compiling birds") && !compiled.contains("new:"),
        "{compiled}"
    );
    assert_eq!(run(&program), "1\nbody { color: red }\n");

    // The same files in another order of writing and with other times.
    let before = fs::read(&program).unwrap();
    let style = root.join("public/style.css");
    fs::remove_file(&style).unwrap();
    write(root, "public/style.css", "body { color: red }");
    assert_eq!(packing(&succeeds(root, &["build"])), Vec::<&str>::new());
    assert_eq!(fs::read(&program).unwrap(), before);
}

#[test]
fn a_library_brings_its_files_and_only_used_ones_are_packed() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let package = |name: &str, rest: &str| {
        let text = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}");
        write(root, &format!("{name}/finch.toml"), text);
    };
    package(
        "wren",
        "[files]\npages = \"public\"\nstarter = \"web/start\"\n",
    );
    write(root, "wren/public/a", "from wren");
    write(
        root,
        "wren/web/start/b",
        "a starter that only another program needs",
    );
    write(
        root,
        "wren/src/lib.finch",
        "import fs\nimport wren.pages\nimport wren.starter\n\npub func text() -> String { pages.root().readString(\"a\").unwrapOr(\"none\") }\n\npub func start() -> fs.Root { starter.root() }\n",
    );
    package(
        "app",
        "[dependencies]\nwren = { path = \"../wren\" }\n[files]\npages = \"public\"\n",
    );
    write(root, "app/public/a", "from app");
    // A module of the package has the name of a standard one.
    write(root, "app/src/fs/fs.finch", "pub func own() -> Int { 7 }\n");
    write(
        root,
        "app/src/main.finch",
        "import app.own\nimport wren\nimport wren.pages\n\nfunc main() {\n    print(wren.text())\n    print(own.text())\n    print(pages.root().readString(\"a\").unwrapOr(\"none\"))\n}\n",
    );
    write(
        root,
        "app/src/own/own.finch",
        "import app.fs\nimport app.pages\n\npub func text() -> String { f\"{fs.own()} {pages.root().readString(\"a\").unwrapOr(\"none\")}\" }\n",
    );
    let app = root.join("app");
    let built = succeeds(&app, &["build"]);
    assert_eq!(
        run(&app.join("target/debug/app")),
        "from wren\n7 from app\nfrom wren\n"
    );
    let lines = packing(&built);
    assert!(
        lines.contains(&"Packing app.pages from public: 1 file, 8 bytes"),
        "{built}"
    );
    assert!(
        lines.contains(&"Packing wren.pages from public: 1 file, 9 bytes"),
        "{built}"
    );
    assert!(!built.contains("starter"), "{built}");
    let bytes = fs::read(app.join("target/debug/app")).unwrap();
    let has = |text: &[u8]| bytes.windows(text.len()).any(|part| part == text);
    assert!(has(b"from wren") && !has(b"a starter that only"));

    // A test program has an entry of its own. It gets the same files.
    write(
        root,
        "app/src/files_tests.finch",
        "import app.own\nimport wren\n\n@Test\nfunc eachPackageReadsItsOwnFiles() {\n    precondition(wren.text() == \"from wren\")\n    precondition(own.text() == \"7 from app\")\n}\n",
    );
    for profile in [&["test"][..], &["test", "--release"]] {
        let text = succeeds(&app, profile);
        assert!(text.contains("1 passed; 0 failed"), "{text}");
    }
}

/// Each check runs on the packed folder, on the same folder on disk and in memory.
const STORAGES: &str = r#"import birds.pages
import fs

func same<T: Equatable>(_ roots: [fs.Root], _ what: String, _ read: (fs.Root) -> Result<T, fs.FsError>) {
    let first = read(roots[0])
    for root in roots {
        let other = read(root)
        let equal = match (first, other) {
            case let (.ok(a), .ok(b)) => a == b
            case let (.err(a), .err(b)) => kind(a) == kind(b)
            case _ => false
        }
        if !equal { print(f"different: {what}") }
        precondition(equal)
    }
}

func kind(_ error: fs.FsError) -> String {
    match error {
        case .notFound(_) => "notFound"
        case .isDirectory(_) => "isDirectory"
        case .notDirectory(_) => "notDirectory"
        case .invalidInput(_) => "invalidInput"
        case .unsupported(_) => "unsupported"
        case _ => f"other {error!r}"
    }
}

func inMemory(_ disk: fs.Root) -> Result<fs.Root, fs.FsError> {
    let root = fs.MemFs.empty().openRoot("/")?
    copy(disk, root, ".")?
    return .ok(root)
}

func copy(_ from: fs.Root, _ to: fs.Root, _ folder: String) -> Result<Void, fs.FsError> {
    for entry in from.readDir(folder)? {
        if entry.kind == .directory {
            copy(from, to, entry.path)?
        } else {
            to.atomicWriteBytes(entry.path, from.readBytes(entry.path)?, createParents: true)?
        }
    }
    return .ok(())
}

func chunks(_ root: fs.Root, _ name: String) -> Result<[UInt8], fs.FsError> {
    var all: [UInt8] = []
    root.readChunks(name) { chunk in
        precondition(!chunk.isEmpty && chunk.count <= 16384)
        all = all.appending(contentsOf: chunk)
        return .ok(())
    }?
    return .ok(all)
}

func names(_ root: fs.Root, _ folder: String) -> Result<[String], fs.FsError> {
    var found: [String] = []
    for entry in root.readDir(folder)? { found = found.appending(f"{entry.name} {entry.path} {entry.kind!r}") }
    return .ok(found)
}

func compareStorages() -> Result<Int, fs.FsError> {
    let disk = fs.openRoot("public")?
    let roots = [pages.root(), disk, inMemory(disk)?]
    let files = ["style.css", "empty", "large", "größe.txt", "a/b/c", "a/b.x", "a-b", "a b/c"]
    let folders = [".", "a", "a/b", "a/", "a b"]
    let wrong = [
        "", "/", "..", "../birds/public/style.css", "a/../style.css", "./empty", "a//b", "/etc/passwd", "a/.", "a/..",
        "a\u{00}b", "style", "style.css2", "nothing/at/all", "style.css/x", "style.css/x/y", "a/b/c/d", "zz",
        "empty/", "\\a", "größ"
    ]
    for name in files.appending(contentsOf: folders).appending(contentsOf: wrong) {
        same(roots, f"readBytes {name}") { root in root.readBytes(name) }
        same(roots, f"readString {name}") { root in root.readString(name) }
        same(roots, f"readChunks {name}") { root in chunks(root, name) }
        same(roots, f"readDir {name}") { root in names(root, name) }
        same(roots, f"metadata {name}") { root in root.metadata(name).map { info in f"{info.exists} {info.kind!r} {if info.isFile() { info.size } else { 0 }}" } }
        same(roots, f"walk {name}") { root in fs.walkIn(root, name).map { all in all.map { entry in entry.path } } }
        same(roots, f"fileToken {name}") { root in root.fileToken(name).map { token in !token.isEmpty } }
    }
    let packed = pages.root().metadata("large")?
    precondition(packed.isReadonly() && packed.size == 100000)
    precondition(fs.globIn(pages.root(), root: ".", pattern: "*.css") == .ok(["style.css"]))
    for name in files { precondition(pages.root().readBytes(name).isOk) }
    return .ok((pages.root().readBytes("large")?).count)
}

@Test
func everyStorageReadsTheSame() { precondition(compareStorages() == .ok(100000)) }

func readWithTokens() -> Result<Int, fs.FsError> {
    let root = pages.root()
    let token = root.fileToken("style.css")?
    precondition(root.fileToken("empty") != .ok(token))
    var seen = 0
    root.readChunks("style.css", matching: .some(token)) { chunk in
        seen += chunk.count
        return .ok(())
    }?
    let other = root.readChunks("empty", matching: .some(token)) { _ in .ok(()) }
    precondition(other.isErr)
    let stopped = root.readChunks("large") { _ in .err(.io("stop")) }
    precondition(stopped == .err(.io("stop")))
    return .ok(seen)
}

@Test
func aTokenNamesOneFile() { precondition(readWithTokens() == .ok(7)) }

func failure<T>(_ result: Result<T, fs.FsError>) -> String {
    match result {
        case .ok(_) => "ok"
        case let .err(e) => kind(e)
    }
}

@Test
func packedFilesRefuseEveryChange() {
    let root = pages.root()
    let answers = [
        failure(root.atomicWriteString("style.css", "x")), failure(root.createNewBytes("new", [1])),
        failure(root.createDirAll("new")), failure(root.removeFile("style.css")), failure(root.stageFile("new")),
        failure(root.stageDirectory("new")), failure(root.openFile("style.css"))
    ]
    for answer in answers { precondition(answer == "unsupported") }
    precondition(failure(root.atomicWriteString("../x", "x")) == "invalidInput")
}

@Test
func manyTasksReadAtOnce() {
    let root = pages.root()
    withScope { scope in
        for _ in 0..<200 {
            scope.spawn { precondition(root.readBytes("large").map { all in all.count } == .ok(100000)) }
        }
    }
}
"#;

#[test]
fn every_read_gives_the_same_on_disk_in_memory_and_packed() {
    let tmp = birds();
    let root = tmp.path();
    let large: Vec<u8> = (0..100_000_u32).map(|n| (n % 251) as u8).collect();
    for (name, bytes) in [
        ("empty", &b""[..]),
        ("large", &large),
        ("größe.txt", "ü".as_bytes()),
        ("a/b/c", b"c"),
        ("a/b.x", b"x"),
        ("a-b", b"-"),
        ("a b/c", b"space"),
    ] {
        write(root, &format!("public/{name}"), bytes);
    }
    write(root, "src/storages_tests.finch", STORAGES);
    for profile in [&["test"][..], &["test", "--release"]] {
        let text = succeeds(root, profile);
        assert!(text.contains("4 passed; 0 failed"), "{text}");
        assert!(packing(&text).is_empty(), "{text}");
    }
}

#[test]
fn a_folder_that_cannot_be_packed_is_an_error() {
    let tmp = birds();
    let root = tmp.path();
    let refused = |reason: &str| {
        for command in ["check", "build", "test"] {
            let (ok, text) = finch(root, &[command]);
            assert!(!ok && text.contains(reason), "{command}: {text}");
        }
    };
    let link = |to: &str, at: &str| std::os::unix::fs::symlink(to, root.join(at)).unwrap();
    let remove = |at: &str| fs::remove_file(root.join(at)).unwrap();
    let entry = |line: &str| {
        write(
            root,
            "finch.toml",
            MANIFEST.replace("pages = \"public\"", line),
        )
    };

    link("/etc/hosts", "public/hosts");
    refused("`hosts` is a link");
    remove("public/hosts");
    link("images", "public/more");
    refused("`more` is a link");
    remove("public/more");
    link("public", "linked");
    entry("pages = \"linked\"");
    refused("is a link, lies behind one");
    link("/", "outside");
    entry("pages = \"outside/usr\"");
    refused("`outside/usr` is a link, lies behind one");
    entry("pages = \"nowhere\"");
    refused("there is no folder `nowhere`");
    entry("pages = \"finch.toml\"");
    refused("there is no folder `finch.toml`");
    write(root, "hidden/.env", "x");
    entry("pages = \"hidden\"");
    refused("there is no file in `hidden`");
    for folder in ["..", "../x", "/etc", ".", "", "a/../../x"] {
        entry(&format!("pages = \"{folder}\""));
        refused("must be a folder in the package");
    }
    entry("\"a-b\" = \"public\"");
    refused("names a module");
    entry("pages = \"public\"");
    let pipe = root.join("public/pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    refused("`pipe` is not a regular file");
    remove("public/pipe");
    write(
        root,
        "src/pages/pages.finch",
        "pub func own() -> Int { 1 }\n",
    );
    refused("duplicate module `birds.pages`");
    refused("Rename that entry");
}

/// The index of a folder is a number that opens it, so no program can make one: not
/// for its own files and not for those of a library that keeps them to itself.
#[test]
fn a_program_can_neither_forge_an_index_nor_ask_for_one() {
    let tmp = birds();
    let root = tmp.path();
    write(
        root,
        "wren/finch.toml",
        "[package]\nname = \"wren\"\nversion = \"0.1.0\"\n\n[files]\nsecret = \"kept\"\n",
    );
    write(root, "wren/kept/a", "a");
    write(root, "wren/src/lib.finch", "pub func one() -> Int { 1 }\n");
    write(
        root,
        "finch.toml",
        format!("{MANIFEST}[dependencies]\nwren = {{ path = \"wren\" }}\n"),
    );
    for value in [
        // A forged index.
        "fs.packedRoot(1)",
        // The index of its own files, and of those of a library.
        "fs.rt_fs_packed_table(\"finch_files_5_birds_pages\")",
        "fs.rt_fs_packed_table(\"finch_files_4_wren_secret\")",
        "fs.packedRoot(fs.rt_fs_packed_table(\"finch_files_4_wren_secret\"))",
    ] {
        write(
            root,
            "src/main.finch",
            format!("import fs\n\nfunc main() {{\n    _ = {value}\n}}\n"),
        );
        let (ok, text) = finch(root, &["check"]);
        assert!(!ok, "{value}: {text}");
        for part in [
            "error[E0234]",
            "src/main.finch:4:9",
            "private function cannot be called here",
        ] {
            assert!(text.contains(part), "{value} lacks {part}: {text}");
        }
    }
}
