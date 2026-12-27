//! The runner against small shell scripts in place of a test program.

use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;

use finch_diagnostics::Span;
use finch_sema::ids::DefId;
use finch_syntax::ast::TestOptions;

/// A program that sources `body` with `$case` set, then writes the records of
/// a case that passed.
fn program(folder: &TestFolder, body: &str) -> std::path::PathBuf {
    let path = folder.path().join("program");
    let script = format!(
        r#"#!/bin/sh
case=$FINCH_INTERNAL_TEST_CASE_INDEX
log=$FINCH_INTERNAL_TEST_CASE_PROGRESS
started() {{ printf '\001\010\000\000\000'"\\00$1"'\000\000\000\000\000\000\000' >> "$log"; }}
started $((case - 1))
{body}
started $case
"#
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn cases(options: &[TestOptions]) -> Vec<HirTestCase> {
    let case = |(index, options): (usize, &TestOptions)| HirTestCase {
        def_id: DefId(0),
        name: format!("case{index}"),
        span: Span::DUMMY,
        options: options.clone(),
    };
    options.iter().enumerate().map(case).collect()
}

fn run(body: &str, options: &[TestOptions], how: RunOptions) -> Vec<(String, Outcome, String)> {
    let folder = TestFolder::create().unwrap();
    let program = program(&folder, body);
    let mut reports = Vec::new();
    run_cases(&program, &folder, &cases(options), &how, |case| {
        reports.push((case.name.to_owned(), case.outcome, case.output));
        Ok(())
    })
    .unwrap();
    let left: Vec<_> = fs::read_dir(folder.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["program"]);
    reports
}

fn jobs(count: usize) -> RunOptions {
    RunOptions {
        jobs: Some(count),
        ..RunOptions::default()
    }
}

#[test]
fn the_report_does_not_depend_on_the_number_of_jobs() {
    let body = r#"
echo "case $case prints"
[ -d "$TMPDIR" ] && [ -z "$(ls -A "$TMPDIR")" ] || exit 7
echo left > "$TMPDIR/file"
sleep 0.0$((6 - case))
case $case in
2) exit 3 ;;
3) echo 'and stops' >&2; kill -s TERM $$ ;;
esac"#;
    let mut options = vec![TestOptions::default(); 5];
    options[0].alone = true;
    let one = run(body, &options, jobs(1));
    let outcomes: Vec<_> = one
        .iter()
        .map(|(name, outcome, _)| (name.as_str(), outcome))
        .collect();
    let failed = |status: i32| {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(status);
        Outcome::Failed(vec![format!("the test program ended: {status}")])
    };
    let [exited, stopped] = [failed(3 << 8), failed(15)];
    assert_eq!(
        outcomes,
        [
            ("case0", &Outcome::Passed),
            ("case1", &exited),
            ("case2", &stopped),
            ("case3", &Outcome::Passed),
            ("case4", &Outcome::Passed),
        ]
    );
    // Only a failure keeps its output, with both streams in their order.
    assert_eq!(one[0].2, "");
    assert_eq!(one[1].2, "case 2 prints\n");
    assert_eq!(one[2].2, "case 3 prints\nand stops\n");
    assert_eq!(run(body, &options, jobs(4)), one);
}

#[test]
fn a_case_that_ends_leaves_no_process_behind() {
    // The child would hold a pipe open, and a runner that reads one would wait.
    let started = Instant::now();
    let folder = tempfile::tempdir().unwrap();
    let children = folder.path().join("children");
    let body = format!(
        "sleep 60 & echo $! >> '{}'\n[ $case = 1 ] || exit 1",
        children.display()
    );
    let reports = run(&body, &vec![TestOptions::default(); 2], jobs(2));
    assert_eq!(reports[0].1, Outcome::Passed);
    assert!(matches!(reports[1].1, Outcome::Failed(_)));
    let children = fs::read_to_string(children).unwrap();
    assert_eq!(children.lines().count(), 2);
    for child in children.lines() {
        let gone = || {
            let shown = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", child])
                .output();
            let shown = shown.unwrap().stdout;
            shown.is_empty() || shown.starts_with(b"Z")
        };
        while !gone() {
            assert!(started.elapsed().as_secs() < 30, "process {child} is left");
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[test]
fn repeated_runs_make_one_report() {
    let folder = tempfile::tempdir().unwrap();
    let count = folder.path().join("count");
    // The second case fails in its third run.
    let body = format!(
        "[ $case = 1 ] && {{ started 1; exit 0; }}\necho run >> '{0}'\n[ $(wc -l < '{0}') -eq 3 ] && echo third && exit 1",
        count.display()
    );
    let how = RunOptions {
        repeat: Some(5),
        ..jobs(1)
    };
    let folder = TestFolder::create().unwrap();
    let program = program(&folder, &body);
    let mut reports = Vec::new();
    run_cases(
        &program,
        &folder,
        &cases(&vec![TestOptions::default(); 2]),
        &how,
        |case| {
            reports.push((case.runs, case.failed_runs, case.output));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        reports,
        [(5, 0, String::new()), (5, 1, "third\n".to_owned())]
    );
}

#[test]
fn a_program_that_cannot_start_fails_each_case() {
    let folder = TestFolder::create().unwrap();
    let missing = folder.path().join("missing");
    let mut failed = 0;
    run_cases(
        &missing,
        &folder,
        &cases(&vec![TestOptions::default(); 3]),
        &jobs(2),
        |case| {
            assert!(
                matches!(&case.outcome, Outcome::Failed(why) if why[0].starts_with("could not run"))
            );
            failed += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(failed, 3);
}

#[test]
fn a_report_that_cannot_be_written_ends_the_run() {
    let started = Instant::now();
    let folder = TestFolder::create().unwrap();
    let program = program(&folder, "[ $case = 1 ] || exec sleep 60");
    let refused = run_cases(
        &program,
        &folder,
        &cases(&vec![TestOptions::default(); 6]),
        &jobs(2),
        |_| Err(io::ErrorKind::BrokenPipe.into()),
    );
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(started.elapsed().as_secs() < 30);
}

#[test]
fn a_case_that_writes_without_end_is_stopped() {
    let started = Instant::now();
    let body = r#"
case $case in
1) echo first; yes ;;
2) yes >> "$log" ;;
3) yes | head -c 70000000 ;;
esac"#;
    let reports = run(body, &vec![TestOptions::default(); 4], jobs(4));
    let reasons = |what| {
        let why = format!("the test {what} more than 64 MiB, so its process was stopped");
        Outcome::Failed(vec![why])
    };
    let outcomes: Vec<_> = reports
        .iter()
        .map(|(_, outcome, _)| outcome.clone())
        .collect();
    assert_eq!(
        outcomes,
        [
            reasons("printed"),
            reasons("recorded"),
            // Done before anybody looked, perhaps.
            reasons("printed"),
            Outcome::Passed
        ]
    );
    // The report shows the end only.
    assert_eq!(reports[0].2.len(), 1 << 20);
    assert!(started.elapsed().as_secs() < 30);
}

#[test]
fn cases_that_share_a_name_take_turns_beside_the_others() {
    let folder = tempfile::tempdir().unwrap();
    let place = folder.path().display();
    // Cases 1 and 2 share one name, 3 and 4 another one. A run fails if it
    // finds the lock of its name. The first runs of 1, 3 and 5 wait until all
    // three have begun, so they only pass if they run at the same time.
    let body = format!(
        r#"cd '{place}'
name=$(((case + 1) / 2))
mkdir lock$name || exit 9
echo begun >> begun$case
tries=0
case $case in 1|3|5)
  until [ -e begun1 ] && [ -e begun3 ] && [ -e begun5 ]; do
    tries=$((tries + 1)); [ $tries -lt 600 ] || exit 8
    sleep 0.05
  done
esac
sleep 0.02
rmdir lock$name"#
    );
    let sharing = |name: &str| TestOptions {
        sharing: Some(name.to_owned()),
        ..TestOptions::default()
    };
    let options = [
        sharing("postgres"),
        sharing("postgres"),
        sharing("mysql"),
        sharing("mysql"),
        sharing("a file"),
    ];
    let how = RunOptions {
        repeat: Some(4),
        ..jobs(8)
    };
    let reports = run(&body, &options, how);
    let expected: Vec<_> = (0..5)
        .map(|index| (format!("case{index}"), Outcome::Passed, String::new()))
        .collect();
    assert_eq!(reports, expected);
}
