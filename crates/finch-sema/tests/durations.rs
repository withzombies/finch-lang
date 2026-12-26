//! Limits, pauses and intervals take a `time.Duration`.

use finch_diagnostics::render_plain;
use finch_sema::check_source;

fn errors(body: &str) -> String {
    let source = format!("import tasks\nimport time\n{body}");
    let out = check_source("durations.finch", &source);
    let diagnostics = out.diagnostics.diagnostics();
    let texts = diagnostics.iter().map(|d| render_plain(&out.source_map, d));
    texts.collect::<Vec<_>>().join("\n")
}

fn rejects(body: &str, wanted: &[&str]) {
    let text = errors(body);
    for part in wanted {
        assert!(text.contains(part), "`{part}` is missing:\n{text}");
    }
}

#[test]
fn a_constant_duration_can_be_a_default() {
    let text = errors(
        "let longest = time.Duration.seconds(2 * 30)
let never: time.Duration? = .some(Duration.zero())
struct Limits {
    let wait: time.Duration = time.Duration.milliseconds(50)
    let read: time.Duration? = .some(time.Duration.hours(1))
}
func rest(_ pause: time.Duration = time.Duration.minutes(1), upTo: time.Duration? = nil) {
    tasks.sleep(pause)
}
func main() {
    rest()
    rest(longest, upTo: never)
    rest(Limits().wait, upTo: Limits().read)
}
",
    );
    assert!(text.is_empty(), "{text}");
}

#[test]
fn a_duration_that_is_no_constant_is_refused_where_one_is_needed() {
    rejects(
        "let huge = time.Duration.hours(Int.max)\n",
        &[
            "E0405",
            "durations.finch:3:12",
            "the duration does not fit in milliseconds",
        ],
    );
    for call in [
        "milliseconds(-1)",
        "seconds(-1)",
        "minutes(1 - 2)",
        "hours(-1)",
    ] {
        rejects(
            &format!("let back = time.Duration.{call}\n"),
            &[
                "E0405",
                "durations.finch:3:",
                "a duration cannot be negative",
            ],
        );
    }
    rejects(
        "func now() -> Int { 1 }\nlet later = time.Duration.seconds(now())\n",
        &["E0405", "durations.finch:4:35"],
    );
}

#[test]
fn a_plain_number_is_no_limit() {
    let help = "say the unit, for example `time.Duration.milliseconds(value)`";
    for (call, at) in [
        ("tasks.sleep(5)", "3:27"),
        (
            "_ = Semaphore(1).withPermit(waitingAtMost: 5) { 1 }",
            "3:43",
        ),
        ("_ = [1].stream().batched(size: 2, flushAfter: 5)", "3:49"),
        (
            "_ = Socket.connect(host: \"a\", port: 1, timeout: 5)",
            "3:54",
        ),
    ] {
        rejects(&format!("func main() {{ {call} }}\n"), &["E0371", at, help]);
    }
    rejects(
        "func main() { tasks.sleep(milliseconds: 5) }\n",
        &["E0236", "3:27"],
    );
}
