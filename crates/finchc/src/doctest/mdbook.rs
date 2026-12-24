//! mdBook custom JSON preprocessor protocol (`[context, book]` on stdin/stdout)
//! for verifying and expanding Finch documentation chapters.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;

use finch_abi::SupportedTarget;
use finch_bindgen::validate_target;
use finch_diagnostics::ColorMode;
use serde_json::Value as JsonValue;

use super::extract::chapter_doctests;
use super::{DoctestBlock, DoctestOptions, DoctestReport};
use crate::driver::DriverError;
use crate::stdlib_docs::Reference;

/// Checks an mdBook custom preprocessor `[context, book]` JSON payload and returns
/// the verification [`DoctestReport`] alongside the expanded serialized `book`
/// JSON (suitable for writing to `stdout` when `report.all_passed()`).
///
/// Supports both mdBook v0.5 (`book["items"]`) and mdBook v0.4 (`book["sections"]`),
/// traversing chapters and nested `sub_items` recursively while skipping non-chapter
/// entries (`PartTitle`, `Separator`).
pub fn check_mdbook_preprocessor_json(
    input_json: &str,
    target: Option<&str>,
    release: bool,
    color: ColorMode,
) -> Result<(DoctestReport, String), DriverError> {
    check_mdbook(
        input_json,
        &DoctestOptions {
            target: target.map(str::to_owned),
            release,
            ..DoctestOptions::default()
        },
        color,
    )
}

pub(super) fn check_mdbook(
    input_json: &str,
    opts: &DoctestOptions,
    color: ColorMode,
) -> Result<(DoctestReport, String), DriverError> {
    let resolved_target = validate_target(opts.target.as_deref())?;
    let mut root: JsonValue = serde_json::from_str(input_json).map_err(|err| DriverError::Io {
        action: "parse mdBook preprocessor JSON from",
        path: PathBuf::from("<stdin>"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })?;

    let Some(pair) = root.as_array() else {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a 2-element JSON array `[context, book]`",
            ),
        });
    };
    let (Some(_context), Some(book)) = (pair.first(), pair.get(1)) else {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a 2-element JSON array `[context, book]`",
            ),
        });
    };
    if pair.len() != 2 {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "expected a 2-element JSON array `[context, book]`, got {} elements",
                    pair.len()
                ),
            ),
        });
    }

    let key = if book.get("items").is_some() {
        "items"
    } else {
        "sections"
    };
    let Some(book) = root.as_array_mut().and_then(|arr| arr.get_mut(1)) else {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a 2-element JSON array `[context, book]`",
            ),
        });
    };
    let Some(items) = book.get_mut(key).and_then(JsonValue::as_array_mut) else {
        return Err(DriverError::Io {
            action: "validate mdBook book JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected `book.items` (mdBook 0.5+) or `book.sections` (mdBook 0.4) array",
            ),
        });
    };

    let mut report = DoctestReport::default();
    let mut blocks = Vec::new();
    collect_mdbook_items(
        items,
        resolved_target,
        &mut report,
        &mut Reference::default(),
        &mut blocks,
    )?;
    report.check(blocks, resolved_target, opts, None, color)?;

    let book_json = serde_json::to_string(book).map_err(|err| DriverError::Io {
        action: "serialize mdBook book JSON to",
        path: PathBuf::from("<stdout>"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })?;

    Ok((report, book_json))
}

fn collect_mdbook_items(
    items: &mut [JsonValue],
    target: SupportedTarget,
    report: &mut DoctestReport,
    reference: &mut Reference,
    blocks: &mut Vec<DoctestBlock>,
) -> Result<(), DriverError> {
    for item in items {
        let Some(chapter) = item.get_mut("Chapter").and_then(JsonValue::as_object_mut) else {
            continue;
        };

        report.files_scanned += 1;

        let chapter_label = chapter
            .get("source_path")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                chapter
                    .get("path")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                chapter
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("<chapter>");
        let chapter_path = PathBuf::from(chapter_label);

        if let Some(JsonValue::String(content)) = chapter.get_mut("content") {
            blocks.extend(chapter_doctests(reference, &chapter_path, content, target)?);
        }

        if let Some(sub_items) = chapter
            .get_mut("sub_items")
            .and_then(JsonValue::as_array_mut)
        {
            collect_mdbook_items(sub_items, target, report, reference, blocks)?;
        }
    }
    Ok(())
}

/// Runs the mdBook custom preprocessor protocol on `stdin` / `stdout` / `stderr`.
///
/// Reads `[context, book]` JSON from `stdin`, checks every ` ```finch ` block in
/// every chapter through `finch-syntax` + `finch-sema` + `finch-mir`, and:
/// - On success: writes warnings and a concise summary to `stderr`, emits the
///   book with standard library markers expanded to `stdout`, and returns `Ok(0)`.
/// - On failure: writes all rendered diagnostics to `stderr` (leaving `stdout`
///   empty) and returns `Ok(1)` so `mdbook build` / `mdbook serve` aborts.
pub fn run_mdbook_preprocessor(
    target: Option<&str>,
    release: bool,
    color: ColorMode,
) -> Result<u8, DriverError> {
    run_preprocessor(
        &DoctestOptions {
            target: target.map(str::to_owned),
            release,
            ..DoctestOptions::default()
        },
        color,
    )
}

pub(super) fn run_preprocessor(opts: &DoctestOptions, color: ColorMode) -> Result<u8, DriverError> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(DriverError::io(
            "read mdBook preprocessor JSON from",
            &PathBuf::from("<stdin>"),
        ))?;

    let (report, book_json) = check_mdbook(&input, opts, color)?;
    eprint!("{}", report.render_warnings());

    if report.all_passed() {
        if report.ignored > 0 {
            eprintln!(
                "[finch-doctest] Checked {} Finch code blocks across {} chapters (0 errors, {} ignored)",
                report.passed, report.files_scanned, report.ignored
            );
        } else {
            eprintln!(
                "[finch-doctest] Checked {} Finch code blocks across {} chapters (0 errors)",
                report.passed, report.files_scanned
            );
        }
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(book_json.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(DriverError::io(
                "write mdBook book JSON to",
                &PathBuf::from("<stdout>"),
            ))?;
        Ok(0)
    } else {
        eprint!(
            "[finch-doctest] {} Finch code block(s) failed across {} chapters:\n{}",
            report.failed,
            report.files_scanned,
            report.render_results()
        );
        Ok(1)
    }
}
