//! Exercise ownership through an ordinary Rust library that invokes a
//! callback on an OS thread. Only owned data crosses the bridge. The worker
//! can never run a Finch closure, or retain a borrowed Finch buffer.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

#[path = "rust_callbacks/async_cases.rs"]
mod async_cases;

// Run the same packages a reader can open in stress/rust_callbacks.
// Use a private copy for each negative test and its Cargo build products.
fn fixture(name: &str) -> TempDir {
    let project = TempDir::new().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../stress/rust_callbacks")
        .join(name);
    fs::create_dir_all(project.path().join("src")).unwrap();
    fs::create_dir_all(project.path().join("callbacks/src")).unwrap();
    for file in [
        "finch.toml",
        "src/main.finch",
        "callbacks/Cargo.toml",
        "callbacks/src/lib.rs",
    ] {
        fs::copy(root.join(file), project.path().join(file)).unwrap();
    }
    if name == "sdk" {
        // The private fixture moved outside the source checkout. Resolve
        // just its workspace path dependency relative to the original.
        let path = project.path().join("callbacks/Cargo.toml");
        let mut cargo: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let sdk = &mut cargo["dependencies"]["finch-runtime"]["path"];
        let absolute = root
            .join("callbacks")
            .join(sdk.as_str().unwrap())
            .canonicalize()
            .unwrap();
        *sdk = absolute.to_str().unwrap().into();
        fs::write(&path, toml::to_string(&cargo).unwrap()).unwrap();
    }
    project
}

fn configure(project: &TempDir, edit: impl FnOnce(&mut toml::Value)) {
    let path = project.path().join("finch.toml");
    let mut manifest: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    edit(&mut manifest["rust"]["callback"]);
    fs::write(path, toml::to_string(&manifest).unwrap()).unwrap();
}

fn run(project: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_finch"))
        .current_dir(project.path())
        .env("CARGO_NET_OFFLINE", "true")
        .args(args)
        .output()
        .unwrap()
}

fn verify_native(project: &TempDir, expected: &str) {
    for args in [&["run"][..], &["run", "--release"][..]] {
        let out = run(project, args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.trim() == expected,
            "{args:?} {:?}\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn callback_data_survives_task_handoff_and_early_exit_releases_the_worker() {
    let project = fixture("tickets");
    verify_native(&project, "callbacks drained: 1");
    // Repeat on the native stack of the calling worker.
    configure(&project, |binding| {
        binding["blocking"] = toml::Value::Array(vec![])
    });
    verify_native(&project, "callbacks drained: 1");
}

#[test]
fn a_callback_ticket_cannot_be_shared_or_reused_through_a_moved_alias() {
    let project = fixture("tickets");
    let client = fs::read_to_string(project.path().join("src/main.finch")).unwrap();
    for (source, reason) in [
        (
            client.replace("answer(move ticket)", "answer(ticket)"),
            "Rust handle `Ticket` has mutable or consuming operations",
        ),
        (
            client.replace(
                "precondition(back.completed())",
                "precondition(alias.completed())",
            ),
            "cannot use `alias` after its region was transferred",
        ),
    ] {
        fs::write(project.path().join("src/main.finch"), source).unwrap();
        let out = run(&project, &["check"]);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && errors.contains(reason) && errors.contains("main.finch:"),
            "expected {reason}: {errors}"
        );
    }
}

#[test]
fn rejects_function_pointers_that_could_run_without_a_finch_task() {
    let project = fixture("tickets");
    let src = project.path().join("callbacks/src/lib.rs");
    let code = fs::read_to_string(&src).unwrap();
    configure(&project, |binding| {
        binding["exports"]
            .as_array_mut()
            .unwrap()
            .push("unscoped".into());
    });
    for ty in [
        "fn(i64) -> i64",
        "unsafe fn(i64) -> i64",
        "extern \"C\" fn(i64) -> i64",
        "&dyn Fn(i64) -> i64",
    ] {
        fs::write(&src, format!("{code}\npub fn unscoped(_f: {ty}) {{}}\n")).unwrap();
        let out = run(&project, &["check"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && error.contains("unscoped")
                && error.contains("callback parameter")
                && error.contains("without a Finch task")
                && error.contains("stress/rust_callbacks/tickets"),
            "checking {ty} got {error}"
        );
    }
}

#[test]
fn a_task_local_callback_ticket_cannot_move_without_the_rust_thread_safety_proof() {
    let project = fixture("tickets");
    configure(&project, |binding| {
        binding["send_types"] = toml::Value::Array(vec![]);
        binding["blocking"] = toml::Value::Array(vec![]);
    });
    let out = run(&project, &["check"]);
    let diagnostic = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && diagnostic.contains("cannot change tasks")
            && diagnostic.contains("main.finch:"),
        "{diagnostic}"
    );
}

#[test]
fn a_finch_wrapper_cannot_hide_a_task_local_handle_in_either_direction() {
    let project = fixture("tickets");
    let main = project.path().join("src/main.finch");
    for (body, context) in [
        (
            "let box = makeBox()\n    par let answer = inspect(move box)\n    print(answer)",
            "child argument",
        ),
        (
            "par let box = makeBox()\n    print(inspect(box))",
            "child result",
        ),
    ] {
        fs::write(
            &main,
            format!(
                r#"import callback
class Box {{ let ticket: callback.Ticket }}
func makeBox() -> Box {{ Box(ticket: callback.Ticket.start("test")) }}
func inspect(_ box: Box) -> Bool {{ box.ticket.completed() }}
func main() {{
    {body}
}}
"#
            ),
        )
        .unwrap();
        // First check the same program with a transferable Rust handle.
        configure(&project, |binding| {
            binding["blocking"] = toml::Value::Array(vec![]);
            binding["send_types"] = toml::Value::Array(vec!["Ticket".into()]);
        });
        let valid = run(&project, &["check"]);
        assert!(
            valid.status.success(),
            "{}",
            String::from_utf8_lossy(&valid.stderr)
        );
        configure(&project, |binding| {
            binding["send_types"] = toml::Value::Array(vec![]);
        });
        let invalid = run(&project, &["check"]);
        let diagnostic = String::from_utf8_lossy(&invalid.stderr);
        assert!(
            !invalid.status.success()
                && diagnostic.contains(context)
                && diagnostic.contains("cannot change tasks")
                && diagnostic.contains("main.finch:"),
            "{diagnostic}"
        );
    }
}

#[test]
fn blocking_methods_run_off_the_creator_and_keep_the_borrow_until_the_reply() {
    let project = fixture("tickets");
    fs::write(
        project.path().join("src/main.finch"),
        r#"import callback
func check() {
    let ticket = callback.Ticket.start("a\u{0}🪶")
    precondition(ticket.offThread())
    precondition(ticket.request() == .some("a\u{0}🪶"))
    let reply = ticket.respond("borrowed " + "é")
    precondition(reply.ok() == .some("[borrowed é]"))
    precondition(ticket.completed())
}

func main() {
    check()
    precondition(callback.drops() == 1)
    print("joined")
}
"#,
    )
    .unwrap();
    verify_native(&project, "joined");
}

#[test]
fn a_local_callback_survives_parking_but_cannot_be_declared_thread_safe() {
    let project = fixture("tickets");
    let src = project.path().join("callbacks/src/lib.rs");
    let mut code = fs::read_to_string(&src).unwrap();
    // Unlike Ticket, this callback really is !Send and !Sync. Calling or
    // releasing it on a pool thread would violate the Rust library's contract.
    code.push_str(
        r#"
pub struct LocalCallback(std::rc::Rc<dyn Fn() -> bool>);
static RELEASED_HERE: AtomicUsize = AtomicUsize::new(0);

impl LocalCallback {
    pub fn new() -> Self {
        let owner = thread::current().id();
        Self(std::rc::Rc::new(move || owner == thread::current().id()))
    }
    pub fn on_owner(&self) -> bool { (self.0)() }
}

impl Drop for LocalCallback {
    fn drop(&mut self) {
        if self.on_owner() { RELEASED_HERE.fetch_add(1, Ordering::SeqCst); }
    }
}

pub fn released_here() -> usize { RELEASED_HERE.load(Ordering::SeqCst) }
"#,
    );
    fs::write(src, code).unwrap();
    configure(&project, |binding| {
        let exports = binding["exports"].as_array_mut().unwrap();
        for name in [
            "LocalCallback::new",
            "LocalCallback::on_owner",
            "released_here",
        ] {
            exports.push(name.into());
        }
    });
    fs::write(
        project.path().join("src/main.finch"),
        r#"import callback
func check() {
    let local = callback.LocalCallback.new()
    let ticket = callback.Ticket.start("owned")
    precondition(local.onOwner())
    precondition(ticket.offThread())
    precondition(ticket.request() == .some("owned"))
    precondition(ticket.respond("done").ok() == .some("[done]"))
    precondition(local.onOwner())
}

func main() {
    check()
    precondition(callback.releasedHere() == 1)
    print("resumed on owner")
}
"#,
    )
    .unwrap();
    verify_native(&project, "resumed on owner");

    // A manifest entry requests a Rust trait check. It cannot override it.
    configure(&project, |binding| {
        binding["send_types"]
            .as_array_mut()
            .unwrap()
            .push("LocalCallback".into());
    });
    let out = run(&project, &["build"]);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && why.contains("LocalCallback")
            && why.contains("__finch_assert_send_sync")
            && why.contains("Rc<"),
        "{why}"
    );
}

#[test]
fn a_blocking_constructor_cannot_hand_a_task_local_result_to_another_thread() {
    let project = fixture("tickets");
    configure(&project, |binding| {
        binding["send_types"] = toml::Value::Array(vec![]);
        binding["blocking"] = toml::Value::Array(vec!["Ticket::start".into()]);
    });
    fs::write(
        project.path().join("src/main.finch"),
        "import callback\nfunc main() { print(callback.drops()) }\n",
    )
    .unwrap();
    let out = run(&project, &["check"]);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && why.contains("Ticket::start") && why.contains("send_types"),
        "{why}"
    );
}

#[test]
fn shared_callback_queue_delivers_owned_bytes_to_two_tasks_and_drops_once() {
    verify_native(&fixture("feeds"), "feeds drained: 1");
}

#[test]
#[ignore = "1,000 sessions per case and profile, plus macOS leaks scans"]
fn stress_callback_handoffs_and_final_release() {
    for (binary, expected) in [
        ("tickets", "callbacks drained: 1000"),
        ("feeds", "feeds drained: 1000"),
        ("futures", "futures drained: 1000"),
        ("sdk", "SDK drained: 1000"),
    ] {
        let project = fixture(binary);
        for profile in ["debug", "release"] {
            let mut args = vec!["run"];
            if profile == "release" {
                args.push("--release");
            }
            args.extend(["--", "--heavy"]);
            let out = run(&project, &args);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.trim() == expected,
                "{binary} {profile}: {stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            #[cfg(target_os = "macos")]
            {
                // leaks reports the scanner's exit code. Check that the
                // instrumented program actually reached its last assertion.
                let path = project.path().join("target").join(profile).join(binary);
                let scan = Command::new("/usr/bin/leaks")
                    .current_dir(project.path())
                    .args(["--quiet", "--atExit", "--"])
                    .arg(path)
                    .arg("--heavy")
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&scan.stdout);
                assert!(
                    scan.status.success()
                        && stdout.lines().next() == Some(expected)
                        && stdout
                            .lines()
                            .any(|l| l.ends_with(": 0 leaks for 0 total leaked bytes.")),
                    "{binary} {profile}: {stdout}\n{}",
                    String::from_utf8_lossy(&scan.stderr)
                );
            }
        }
    }
}
