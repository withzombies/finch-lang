use super::{configure, fixture, run, verify_native};
use std::fs;
use tempfile::TempDir;

fn reject(project: &TempDir, reason: &str) {
    for command in ["check", "lint"] {
        let out = run(project, &[command]);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && errors.contains(reason),
            "expected {reason} from {command}, got {errors}"
        );
    }
}

#[test]
fn polls_non_send_futures_on_the_owner_and_drops_before_unpinning() {
    verify_native(&fixture("futures"), "futures drained: 1");
}

#[test]
fn sdk_timers_and_owned_jobs_return_to_the_calling_worker() {
    verify_native(&fixture("sdk"), "SDK drained: 1");
}

#[test]
fn async_imports_obey_task_ownership_and_exit_rules() {
    let project = fixture("futures");
    for (body, reason) in [
        (
            "scoped { print(0) } onExit: { print(callback.reply(\"exit\")) }",
            "can suspend and is forbidden in exit actions",
        ),
        (
            "par let child = callback.Local.new(\"x\")\n    print(child.read())",
            "cannot change tasks",
        ),
        (
            "let l = callback.Local.new(\"x\")\n    let alias = l\n    let bytes: [UInt8] = []\n    print(l.wait(\"x\", bytes).isOk)\n    print(alias.read())",
            "cannot use `alias`",
        ),
    ] {
        fs::write(
            project.path().join("src/main.finch"),
            format!("import callback\nfunc main() {{\n    {body}\n}}\n"),
        )
        .unwrap();
        reject(&project, reason);
    }
}

#[test]
fn async_is_never_a_blocking_pool_job() {
    let project = fixture("futures");
    configure(&project, |binding| {
        binding
            .as_table_mut()
            .unwrap()
            .insert("blocking".into(), toml::Value::Array(vec!["reply".into()]));
    });
    reject(&project, "Remove it from `blocking`");
    let project = fixture("tickets");
    configure(&project, |binding| {
        binding
            .as_table_mut()
            .unwrap()
            .insert("runtime".into(), "tokio".into());
    });
    reject(&project, "requires at least one selected `async fn`");
}

#[test]
fn only_call_scoped_borrows_can_cross_the_bridge() {
    let project = fixture("futures");
    let src = project.path().join("callbacks/src/lib.rs");
    for (path, decl) in [
        ("keep", "pub fn keep(_s: &'static str) {}"),
        ("keep", "pub async fn keep(_b: &'static [u8]) {}"),
        ("keep", "pub async fn keep<'a: 'static>(_s: &'a str) {}"),
        (
            "keep",
            "pub async fn keep<'a>(_b: &'a [u8]) where 'a: 'static {}",
        ),
        (
            "Local::keep",
            "pub struct Local; impl Local { pub async fn keep(&'static self) {} }",
        ),
    ] {
        configure(&project, |binding| {
            binding["exports"] = toml::Value::Array(vec![path.into()]);
        });
        fs::write(&src, decl).unwrap();
        reject(&project, "cannot satisfy a `'static` input");
    }
}

#[test]
fn timeout_drops_pending_future_and_leaves_other_return_slots_usable() {
    let project = fixture("futures");
    configure(&project, |binding| {
        binding["exports"] = "*".into();
    });
    fs::write(
        project.path().join("callbacks/src/lib.rs"),
        r#"
use std::sync::atomic::{AtomicUsize, Ordering};
static DROPPED: AtomicUsize = AtomicUsize::new(0);
struct Guard;
impl Drop for Guard {
    fn drop(&mut self) { DROPPED.fetch_add(1, Ordering::SeqCst); }
}
pub async fn stalled() -> Result<i64, String> {
    let _guard = Guard;
    std::future::pending().await
}
pub async fn count() -> usize { DROPPED.load(Ordering::SeqCst) }
pub async fn echo(n: f64) -> f64 { n }
pub async fn text() -> &'static str { "copied" }
"#,
    )
    .unwrap();
    fs::write(
        project.path().join("src/main.finch"),
        r#"
import callback
import tasks
import time
func main() {
    let result = tasks.withTimeout(time.Duration.milliseconds(100)) { () -> Result<Int, String> in
        return callback.stalled()
    }
    guard case .err(.expired) = result else { precondition(false); return }
    precondition(Int(callback.count()) == 1)
    precondition(callback.echo(-3.5) == -3.5)
    print(callback.text())
}
"#,
    )
    .unwrap();
    verify_native(&project, "copied");
}
#[test]
#[ignore = "requires Tokio 1.x and its runtime, net and timer dependencies in Cargo's cache"]
fn tokio_is_entered_only_while_polling_and_dropping_the_import() {
    verify_native(&fixture("tokio_driver"), "42");
}
