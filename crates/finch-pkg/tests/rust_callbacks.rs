//! Exercise ownership through an ordinary Rust library that invokes a
//! callback on an OS thread. Only owned data crosses the bridge. The worker
//! can never run a Finch closure, or retain a borrowed Finch buffer.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const LIB: &str = r#"
use std::sync::{Mutex, mpsc, atomic::{AtomicUsize, Ordering}};
use std::thread;
use std::time::{Duration, Instant};

static DROPS: AtomicUsize = AtomicUsize::new(0);
static ABANDONED: AtomicUsize = AtomicUsize::new(0);
const LIMIT: Duration = Duration::from_secs(10);

// Stand in for a Rust library calling us asynchronously. This closure
// owns its input, and outlives the Finch call that registered it.
fn run_callback(input: String, callback: impl FnOnce(String) -> String + Send + 'static)
    -> thread::JoinHandle<String>
{
    let caller = thread::current().id();
    thread::spawn(move || {
        assert_ne!(caller, thread::current().id());
        callback(input)
    })
}

pub struct Ticket {
    creator: thread::ThreadId,
    requests: Mutex<mpsc::Receiver<String>>,
    reply: Option<mpsc::Sender<String>>,
    worker: Option<thread::JoinHandle<String>>,
}

impl Ticket {
    pub fn start(input: String) -> Self {
        let (submit, requests) = mpsc::channel();
        let (reply, receive) = mpsc::channel();
        let worker = run_callback(input, move |data| {
            if submit.send(data).is_ok() {
                match receive.recv_timeout(LIMIT) {
                    Ok(output) => return format!("[{output}]"),
                    Err(mpsc::RecvTimeoutError::Timeout) => return "timeout".into(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {}
                }
            }
            ABANDONED.fetch_add(1, Ordering::SeqCst);
            "closed".into()
        });
        Self { creator: thread::current().id(), requests: Mutex::new(requests), reply: Some(reply), worker: Some(worker) }
    }

    pub fn request(&mut self) -> Option<String> {
        self.requests.get_mut().ok()?.recv_timeout(LIMIT).ok()
    }

    pub fn respond(&mut self, value: String) -> Result<String, String> {
        let send = self.reply.take().ok_or("already completed")?;
        send.send(value).map_err(|_| "worker closed")?;
        self.worker.take().ok_or("missing worker")?.join().map_err(|_| "worker failed".into())
    }

    pub fn off_thread(&self) -> bool {
        self.creator != thread::current().id()
    }

    pub fn completed(&self) -> bool { self.worker.is_none() }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Dropping an unused sender wakes the callback. No join in Drop.
        self.reply.take();
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn drops() -> usize { DROPS.load(Ordering::SeqCst) }
pub fn abandoned() -> bool {
    let start = Instant::now();
    while ABANDONED.load(Ordering::SeqCst) == 0 && start.elapsed() < LIMIT {
        thread::yield_now();
    }
    ABANDONED.load(Ordering::SeqCst) == 1
}

// A raw callback could escape or run without any Finch task on its thread.
pub fn unscoped(f: fn(i64) -> i64) -> i64 { f(7) }
"#;

const CLIENT: &str = r#"
import callback

// This is the only place that invokes the Finch closure. It is an ordinary
// call on the owner task, after the foreign operation has returned.
func service(_ ticket: callback.Ticket, _ transform: (String) -> String) -> String {
    guard let request = ticket.request() else { return "no request" }
    return ticket.respond(transform(request)).unwrapOr("failed")
}

func answer(_ ticket: callback.Ticket) -> (callback.Ticket, String) {
    var calls = 0
    let reply = service(ticket) { text in
        calls += 1
        return "reply " + text
    }
    precondition(calls == 1)
    return (ticket, reply)
}

func roundTrip() {
    var original = "🐦\u{0}é"
    let ticket = callback.Ticket.start(original)
    original = "changed"
    let alias = ticket
    par let response = answer(move ticket)
    let (back, value) = response
    precondition(back.completed())
    precondition(value == "[reply 🐦\u{0}é]")
    precondition(original == "changed")
    precondition(back.respond("again").isErr)
}

func abandon() {
    let ticket = callback.Ticket.start("unanswered")
    precondition(ticket.request() == .some("unanswered"))
    // Return without replying while Rust is waiting on the callback.
}

func main() {
    roundTrip()
    precondition(callback.drops() == 1)
    abandon()
    precondition(callback.drops() == 2)
    precondition(callback.abandoned())
    print("callbacks drained")
}
"#;

fn project() -> TempDir {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("callbacks/src")).unwrap();
    fs::write(
        root.join("callbacks/Cargo.toml"),
        r#"[package]
name = "callbacks"
version = "0.1.0"
edition = "2024"

[workspace]
"#,
    )
    .unwrap();
    fs::write(root.join("callbacks/src/lib.rs"), LIB).unwrap();
    fs::write(
        root.join("finch.toml"),
        r#"[package]
name = "client"
version = "0.1.0"

[rust.callback]
crate = "callbacks"
path = "callbacks"
send_types = ["Ticket"]
exports = ["Ticket::start", "Ticket::request", "Ticket::respond", "Ticket::completed", "drops", "abandoned"]
"#,
    ).unwrap();
    fs::write(root.join("src/main.finch"), CLIENT).unwrap();
    temp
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
    let project = project();
    verify_native(&project, "callbacks drained");
    // Repeat with both handoffs in place, as in the user guide.
    enable_blocking(&project, r#""Ticket::request", "Ticket::respond""#, true);
    verify_native(&project, "callbacks drained");
}

#[test]
fn a_callback_ticket_cannot_be_shared_or_reused_through_a_moved_alias() {
    let project = project();
    for (source, reason) in [
        (
            CLIENT.replace("answer(move ticket)", "answer(ticket)"),
            "move",
        ),
        (
            CLIENT.replace(
                "precondition(back.completed())",
                "precondition(alias.completed())",
            ),
            "alias",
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
    let project = project();
    let p = project.path().join("finch.toml");
    let manifest = fs::read_to_string(&p).unwrap();
    fs::write(
        p,
        manifest.replace("exports = [", r#"exports = ["unscoped", "#),
    )
    .unwrap();
    let out = run(&project, &["check"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && error.contains("unscoped") && error.contains("callback"),
        "{error}"
    );
}

#[test]
fn a_task_local_callback_ticket_cannot_move_without_the_rust_thread_safety_proof() {
    let project = project();
    let file = project.path().join("finch.toml");
    let manifest = fs::read_to_string(&file).unwrap();
    fs::write(file, manifest.replace("send_types = [\"Ticket\"]\n", "")).unwrap();
    let out = run(&project, &["check"]);
    let diagnostic = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && diagnostic.contains("cannot change tasks")
            && diagnostic.contains("main.finch:"),
        "{diagnostic}"
    );
}

fn enable_blocking(project: &TempDir, calls: &str, send: bool) {
    let file = project.path().join("finch.toml");
    let mut manifest = fs::read_to_string(&file).unwrap().replace(
        "exports = [",
        &format!("blocking = [{calls}]\nexports = [\"Ticket::off_thread\", "),
    );
    if !send {
        manifest = manifest.replace("send_types = [\"Ticket\"]\n", "");
    }
    fs::write(file, manifest).unwrap();
}

#[test]
fn blocking_methods_run_off_the_creator_and_keep_the_borrow_until_the_reply() {
    let project = project();
    enable_blocking(
        &project,
        r#""Ticket::off_thread", "Ticket::request", "Ticket::respond""#,
        true,
    );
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
fn a_blocking_constructor_cannot_hand_a_task_local_result_to_another_thread() {
    let project = project();
    enable_blocking(&project, r#""Ticket::start""#, false);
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
    let project = project();
    fs::write(
        project.path().join("callbacks/src/lib.rs"),
        r#"
use std::sync::{Mutex, mpsc, atomic::{AtomicUsize, Ordering}};
use std::thread;
use std::time::Duration;

static DROPS: AtomicUsize = AtomicUsize::new(0);

fn produce(input: Vec<u8>, mut on_data: impl FnMut(Vec<u8>) + Send + 'static) {
    thread::spawn(move || {
        on_data(input);
        on_data(vec![9]);
    });
}

pub struct Feed(Mutex<mpsc::Receiver<Vec<u8>>>);
impl Feed {
    pub fn start(input: Vec<u8>) -> Self {
        let (tx, rx) = mpsc::channel();
        produce(input, move |chunk| { let _ = tx.send(chunk); });
        Self(Mutex::new(rx))
    }

    pub fn pull(&self) -> Result<Option<Vec<u8>>, String> {
        let rx = self.0.lock().map_err(|_| "lost receiver")?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => Err("timeout".into()),
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); }
}

pub fn drops() -> usize { DROPS.load(Ordering::SeqCst) }
"#,
    )
    .unwrap();
    fs::write(
        project.path().join("finch.toml"),
        r#"[package]
name = "source"
version = "0.1.0"

[rust.callback]
crate = "callbacks"
path = "callbacks"
send_types = ["Feed"]
exports = ["Feed::start", "Feed::pull", "drops"]
blocking = ["Feed::pull"]
"#,
    )
    .unwrap();
    fs::write(
        project.path().join("src/main.finch"),
        r#"import callback

func read(_ feed: callback.Feed) -> Int {
    let result = feed.pull()
    precondition(result.isOk)
    guard let bytes = result.unwrapOr(nil) else { return 0 }
    if bytes.count == 1 {
        precondition(bytes[0] == 9)
        return 1
    }
    precondition(bytes.count == 3 && bytes[0] == 0 && bytes[1] == 255 && bytes[2] == 1)
    return 3
}

func collect() {
    var data: [UInt8] = [0, 255, 1]
    let feed = callback.Feed.start(data)
    data[0] = 42
    par let a = read(feed)
    par let b = read(feed)
    precondition(a + b == 4 && a != b)
    precondition(read(feed) == 0)
    precondition(data[0] == 42)
}

func main() {
    collect()
    precondition(callback.drops() == 1)
    print("drained")
}
"#,
    )
    .unwrap();
    verify_native(&project, "drained");
}
