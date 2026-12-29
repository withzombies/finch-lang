//! A failure that `finch fuzz` found, as a file. It holds every choice of the try,
//! one in each line, and `finch test` runs the test with it again. If the test
//! draws something else by now, the case is skipped and not run with other values.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

use finch_abi::draws::{Choice, FloatLimits, Plan, Tries};

use super::explain::finish;
use super::process::{Case, Ended};
use super::{Finished, Outcome, milliseconds};

/// The first line of such a file.
const HEADER: &str = "finch failure 1";

#[derive(Debug, Clone, PartialEq)]
pub struct SavedFailure {
    /// How a report names the file.
    label: String,
    /// The choices, or why the test cannot run with them.
    list: Result<Vec<Choice>, String>,
}

impl SavedFailure {
    /// Read a file. One that nobody can read has its place in the report too.
    pub fn read(path: &Path, label: String) -> Self {
        let text = fs::read_to_string(path);
        let list = text
            .map_err(|error| format!("could not read the file: {error}"))
            .and_then(|text| read(&text).map_err(|line| format!("{label}:{line} is no choice")));
        Self { label, list }
    }

    /// A file whose test is gone.
    pub fn without_test(label: String, test: &str) -> Self {
        let why = format!("no test `{test}` with a `testing.Draw` is there. Delete {label}");
        Self {
            label,
            list: Err(why),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// The plan for the only try, or why there is none.
    pub(super) fn plan(&self, limit: Duration, traces: bool) -> Result<Plan, &str> {
        let list = self.list.as_ref().map_err(String::as_str)?;
        Ok(Plan {
            limit_ms: milliseconds(limit),
            left_ms: Some(milliseconds(limit)),
            traces,
            memory: None,
            counts: None,
            tries: Tries::Exact(list.clone()),
        })
    }

    pub(super) fn run(&self, case: Case<'_>, limit_ms: u64) -> Finished {
        let limit = Duration::from_millis(limit_ms);
        let plan = match self.plan(limit, true) {
            Ok(plan) => plan,
            Err(why) => {
                return Finished {
                    outcome: Outcome::Skipped(why.to_owned()),
                    output: String::new(),
                    how: String::new(),
                };
            }
        };
        let mut ended = case.run_tries(&plan, limit, None);
        self.judge(&mut ended);
        let drawn = std::mem::take(&mut ended.tried.drawn);
        match ended.outcome {
            Outcome::Failed(_) => finish(ended, String::new(), None, &drawn),
            _ => ended.into(),
        }
    }

    /// A test that did not take the values has not run, whatever became of it.
    pub(super) fn judge(&self, ended: &mut Ended) {
        let tried = &mut ended.tried;
        let why = if let Some(position) = tried.unfit {
            let line = position + 2;
            format!(
                "the test draws other values since this was saved, from {}:{line} on",
                self.label
            )
        } else if tried.is_left_out() && ended.outcome == Outcome::Passed {
            let why = tried.why.take().unwrap_or_default();
            format!("the test left out these values: {why}")
        } else {
            return;
        };
        ended.outcome = Outcome::Skipped(why);
        ended.output.clear();
    }
}

/// The text of a file with these choices.
pub fn text(list: &[Choice]) -> String {
    let mut out = format!("{HEADER}\n");
    for choice in list {
        // Writing to a text cannot fail.
        let _ = match choice {
            Choice::Int { low, high, value } => writeln!(out, "int {low}...{high}: {value}"),
            Choice::Float { limits, value } => {
                let value = float_text(*value);
                match limits {
                    FloatLimits::Range { low, high } => {
                        let [low, high] = [low, high].map(|end| float_text(*end));
                        writeln!(out, "float {low}...{high}: {value}")
                    }
                    FloatLimits::Any => writeln!(out, "any float: {value}"),
                }
            }
            Choice::Text { most, value } => {
                writeln!(out, "text up to {most}: {}", quoted(value))
            }
            Choice::Bytes { most, value } => {
                let hex: String = value.iter().map(|byte| format!("{byte:02x}")).collect();
                writeln!(out, "bytes up to {most}: {hex}")
            }
            Choice::Item { list } => writeln!(out, "list {list}: item"),
            Choice::End { list } => writeln!(out, "list {list}: end"),
        };
    }
    out
}

/// The choices of a file, or the number of the first line that is none.
fn read(text: &str) -> Result<Vec<Choice>, usize> {
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(1);
    }
    let lines = lines.enumerate();
    lines
        .map(|(index, line)| choice(line).ok_or(index + 2))
        .collect()
}

fn choice(line: &str) -> Option<Choice> {
    // An empty text or no bytes can lose the space at the end of the line.
    let (what, value) = line.split_once(':')?;
    let value = value.strip_prefix(' ').unwrap_or(value);
    Some(if let Some(range) = what.strip_prefix("int ") {
        let (low, high) = range.split_once("...")?;
        let [low, high, value] = [low, high, value].map(|number| number.parse::<i64>().ok());
        Choice::Int {
            low: low?,
            high: high?,
            value: value?,
        }
    } else if let Some(range) = what.strip_prefix("float ") {
        let (low, high) = range.split_once("...")?;
        Choice::Float {
            limits: FloatLimits::Range {
                low: float(low)?,
                high: float(high)?,
            },
            value: float(value)?,
        }
    } else if what == "any float" {
        Choice::Float {
            limits: FloatLimits::Any,
            value: float(value)?,
        }
    } else if let Some(most) = what.strip_prefix("text up to ") {
        Choice::Text {
            most: most.parse().ok()?,
            value: serde_json::from_str(value).ok()?,
        }
    } else if let Some(most) = what.strip_prefix("bytes up to ") {
        Choice::Bytes {
            most: most.parse().ok()?,
            value: bytes(value)?,
        }
    } else {
        let list = what.strip_prefix("list ")?.parse().ok()?;
        match value {
            "item" => Choice::Item { list },
            "end" => Choice::End { list },
            _ => return None,
        }
    })
}

/// Rust writes the shortest number that reads back. Only a NaN has bits that its
/// text does not show.
fn float_text(value: f64) -> String {
    if value.is_nan() {
        format!("NaN {:016x}", value.to_bits())
    } else {
        format!("{value:?}")
    }
}

fn float(text: &str) -> Option<f64> {
    match text.strip_prefix("NaN ") {
        Some(bits) => {
            let value = f64::from_bits(u64::from_str_radix(bits, 16).ok()?);
            value.is_nan().then_some(value)
        }
        None => text.parse().ok(),
    }
}

fn bytes(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes().chunks(2);
    digits
        .map(|pair| {
            let pair = std::str::from_utf8(pair)
                .ok()
                .filter(|pair| pair.len() == 2)?;
            u8::from_str_radix(pair, 16).ok()
        })
        .collect()
}

/// A JSON text in which every character can be seen.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for letter in text.chars() {
        match letter {
            '"' | '\\' => out.extend(['\\', letter]),
            ' '..='~' => out.push(letter),
            _ if letter.is_alphanumeric() => out.push(letter),
            _ => {
                for unit in letter.encode_utf16(&mut [0; 2]) {
                    out += &format!("\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_reads_back_and_names_the_line_that_is_damaged() {
        let float = |limits, value| Choice::Float { limits, value };
        let range = FloatLimits::Range {
            low: -0.5,
            high: 1e300,
        };
        let list = vec![
            Choice::Item { list: 3 },
            Choice::Int {
                low: i64::MIN,
                high: 4,
                value: -7,
            },
            float(range, 0.1),
            float(FloatLimits::Any, -0.0),
            float(FloatLimits::Any, f64::NEG_INFINITY),
            Choice::Text {
                most: 9,
                value: "a: \"\\\n\u{200b}é🐦".into(),
            },
            Choice::Text {
                most: 0,
                value: String::new(),
            },
            Choice::Bytes {
                most: 4,
                value: vec![0, 255],
            },
            Choice::Bytes {
                most: 4,
                value: Vec::new(),
            },
            Choice::End { list: 3 },
        ];
        let file = text(&list);
        assert_eq!(read(&file), Ok(list));
        assert!(
            file.starts_with("finch failure 1\nlist 3: item\nint -9223372036854775808...4: -7\n")
        );
        assert!(
            file.contains("text up to 9: \"a: \\\"\\\\\\u000a\\u200bé\\ud83d\\udc26\"\n"),
            "{file}"
        );
        // An editor can take the space at the end of a line.
        assert_eq!(read(&file.replace(": \n", ":\n")), read(&file));
        assert_eq!(read(&file.replace("00ff", "00f")), Err(9));
        assert_eq!(read(&file.replace("item", "more")), Err(2));
        assert_eq!(read("finch failure 2\n"), Err(1));

        let odd = f64::from_bits(0xfff8_0000_0000_0007);
        let back = read(&text(&[float(FloatLimits::Any, odd)])).unwrap();
        let [Choice::Float { value, .. }] = back[..] else {
            panic!("{back:?}");
        };
        assert_eq!(value.to_bits(), odd.to_bits());
    }
}
