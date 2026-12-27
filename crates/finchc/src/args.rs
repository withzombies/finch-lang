//! Command-line arguments for `finch` and `finchc`. A command matches each
//! argument against its own options. Reading values, both spellings of
//! `--name value` and `--name=value`, and refusing the rest happen here.

use core::slice;

use crate::testing::RunOptions;

/// Each driver renders these using its own command name and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    MissingValue(String),
    MissingArgument(&'static str),
    UnknownFlag(String),
    UnknownFormat(String),
    ExtraPath(String),
    Conflict(&'static str),
}

/// The options of one command, or `None` when the user asks for its help.
pub type Parsed<T> = Result<Option<T>, ArgError>;

pub struct Args<'a> {
    current: &'a str,
    rest: slice::Iter<'a, String>,
}

impl<'a> Args<'a> {
    pub fn new(args: &'a [String]) -> Self {
        Self {
            current: "",
            rest: args.iter(),
        }
    }

    /// Move to the next argument. The other methods refer to it.
    pub fn advance(&mut self) -> Option<&'a str> {
        self.current = self.rest.next()?;
        Some(self.current)
    }

    /// The argument after the current one.
    pub fn following(&mut self) -> Result<String, ArgError> {
        self.rest
            .next()
            .cloned()
            .ok_or_else(|| ArgError::MissingValue(self.current.to_owned()))
    }

    /// The value of the current argument if it is one of the options `names`.
    pub fn value(&mut self, names: &[&str]) -> Result<Option<String>, ArgError> {
        for name in names {
            match self.current.strip_prefix(name) {
                Some("") => return self.following().map(Some),
                Some(rest) if rest.starts_with('=') => return Ok(Some(rest[1..].to_owned())),
                _ => {}
            }
        }
        Ok(None)
    }

    /// The options of a test run, which `finch test` and `finchc test` share.
    pub fn test_run(&mut self, run: &mut RunOptions) -> Result<bool, ArgError> {
        if self.current == "--deny-skips" {
            run.deny_skips = true;
        } else if let Some(count) = self.value(&["--jobs", "-j"])? {
            run.jobs = Some(positive(&count, "--jobs expects a positive integer")?);
        } else if let Some(count) = self.value(&["--repeat"])? {
            run.repeat = Some(positive(&count, "--repeat expects a positive integer")?);
        } else if let Some(count) = self.value(&["--tries"])? {
            let tries = positive(&count, "--tries expects a positive integer")?;
            run.tries = Some(tries as u64);
        } else if let Some(seed) = self.value(&["--seed"])? {
            let refused = |_| ArgError::Conflict("--seed expects an integer that is not negative");
            run.seed = Some(seed.parse().map_err(refused)?);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// `--deny-warnings`, `-D warnings` or `-Dwarnings`.
    pub fn denies_warnings(&mut self) -> Result<bool, ArgError> {
        match self.current {
            "--deny-warnings" | "-Dwarnings" => Ok(true),
            "-D" => match self.following()?.as_str() {
                "warnings" => Ok(true),
                other => Err(ArgError::UnknownFlag(format!("-D {other}"))),
            },
            _ => Ok(false),
        }
    }

    /// Everything after `--`.
    pub fn remaining(&mut self) -> Vec<String> {
        core::mem::take(&mut self.rest).cloned().collect()
    }

    /// Accept the current argument as the command's only path or filter.
    pub fn positional<T: From<&'a str>>(&self, slot: &mut Option<T>) -> Result<(), ArgError> {
        if slot.is_some() || self.current.starts_with('-') {
            return Err(self.unexpected());
        }
        *slot = Some(self.current.into());
        Ok(())
    }

    pub fn unexpected(&self) -> ArgError {
        let arg = self.current.to_owned();
        if arg.starts_with('-') {
            ArgError::UnknownFlag(arg)
        } else {
            ArgError::ExtraPath(arg)
        }
    }
}

fn positive(value: &str, otherwise: &'static str) -> Result<usize, ArgError> {
    let count = value.parse().ok().filter(|count| *count > 0);
    count.ok_or(ArgError::Conflict(otherwise))
}
