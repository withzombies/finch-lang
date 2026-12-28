//! `--changed <branch>`: the lines of a package that differ from a branch.
//!
//! The other side is the commit where the two branches parted. So what others did
//! on that branch since then is not in the answer. This side is what is on the
//! disk, committed or not.

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_diagnostics::lines::FileLines;

use crate::fetch::{plain_git, run};
use crate::linker::BuildError;

/// Compare the package in `folder` with `branch`.
pub(crate) fn since(branch: &str, folder: &Path) -> Result<FileLines, BuildError> {
    let refuse = |reason| BuildError::Changed {
        branch: branch.to_owned(),
        reason,
    };
    find(branch, folder).map_err(refuse)
}

fn find(branch: &str, folder: &Path) -> Result<FileLines, String> {
    let folder = Folder::new(folder)?;
    let commit = format!("{branch}^{{commit}}");
    let known = folder.ask(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &commit,
    ]);
    let known = known.map_err(|_| {
        "git knows no branch or commit of this name here. `git fetch` gets those of a server"
            .to_owned()
    })?;
    let parted = folder.ask(&["merge-base", "HEAD", &known]);
    let parted = parted.map_err(|why| match why.as_str() {
        // It says nothing at all in this case.
        "" => "it has no commit in common with the current one. A clone with `--depth` can lack it"
            .to_owned(),
        why => format!("git found no common commit: {why}"),
    })?;
    let mut lines = FileLines::default();
    // Both list the files in the same order. The first one has their names as they
    // are, while the second one writes some with quotes.
    let kept = "--diff-filter=ACMR";
    let names = folder.diff(&parted, &["--name-only", "-z", kept])?;
    let names = names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    let hunks = folder.diff(&parted, &["--unified=0", "--inter-hunk-context=0", kept])?;
    let mut names = names.map(|name| folder.path(name));
    let mut current = None;
    for line in hunks.split(|byte| *byte == b'\n') {
        // A line of a file never begins like this, because it has a sign before it.
        if line.starts_with(b"diff --git ") {
            current = names.next().flatten();
        } else if let (Some(path), Some(new)) = (&current, new_lines(line)) {
            lines.add(path.clone(), new);
        }
    }
    // What was a link and is a file now is new as a whole.
    let files = folder.diff(&parted, &["--name-only", "-z", "--diff-filter=T"])?;
    let files = files
        .split(|byte| *byte == 0)
        .filter_map(|name| folder.path(name));
    files.for_each(|path| lines.add_file(path));
    let untracked = folder.run(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    let untracked = untracked
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    let untracked = untracked.filter_map(|name| std::str::from_utf8(name).ok());
    untracked.for_each(|name| lines.add_file(folder.named.join(name)));
    Ok(lines)
}

/// The new lines of `@@ -3,2 +4,5 @@`, unless it only removes some.
fn new_lines(header: &[u8]) -> Option<RangeInclusive<u32>> {
    let header = std::str::from_utf8(header.strip_prefix(b"@@ -")?.split(|b| *b == b'@').next()?);
    let (_, new) = header.ok()?.split_once(" +")?;
    let (first, count) = new
        .trim_end()
        .split_once(',')
        .unwrap_or((new.trim_end(), "1"));
    let (first, count) = (first.parse::<u32>().ok()?, count.parse::<u32>().ok()?);
    (count > 0).then(|| first..=first + (count - 1))
}

/// The folder of a package in a repository, which can be larger.
struct Folder {
    /// As the program names it.
    named: PathBuf,
    /// The same from the top of the repository, such as `packages/app/`.
    prefix: String,
}

impl Folder {
    fn new(named: &Path) -> Result<Self, String> {
        let mut this = Self {
            named: named.to_owned(),
            prefix: String::new(),
        };
        let inside = this.ask(&["rev-parse", "--is-inside-work-tree"]);
        match inside.as_deref() {
            Ok("true") => {}
            Err(why) if !why.contains("not a git repository") => return Err(why.to_owned()),
            _ => return Err(format!("{} is in no git repository", named.display())),
        }
        let head = this.ask(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
        head.map_err(|_| "this repository has no commit yet".to_owned())?;
        this.prefix = this.ask(&["rev-parse", "--show-prefix"])?;
        Ok(this)
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut command = plain_git();
        // The texts of git are for us and not for a person.
        command.env("LC_ALL", "C").arg("-C").arg(&self.named);
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        run(self.git(args))
    }

    fn ask(&self, args: &[&str]) -> Result<String, String> {
        let answer = self.run(args)?;
        Ok(String::from_utf8_lossy(&answer).trim_end().to_owned())
    }

    /// What differs in the whole repository from `commit`, whatever the user has
    /// set for the output of git. A file that moved here from another folder keeps
    /// its lines, and git finds that only if it sees both.
    fn diff(&self, commit: &str, how: &[&str]) -> Result<Vec<u8>, String> {
        let fixed = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            "--ignore-submodules",
        ];
        self.run(&[&fixed, how, &[commit, "--"]].concat())
    }

    /// The file that git calls `name`, if it is in this folder.
    fn path(&self, name: &[u8]) -> Option<PathBuf> {
        let name = std::str::from_utf8(name).ok()?;
        let inside = name.strip_prefix(&self.prefix)?;
        (!inside.is_empty()).then(|| self.named.join(inside))
    }
}

#[cfg(test)]
mod tests {
    use super::new_lines;

    #[test]
    fn a_header_names_the_lines_that_are_new() {
        for (header, lines) in [
            ("@@ -3,2 +4,5 @@ func f() {", Some(4..=8)),
            ("@@ -3 +4 @@", Some(4..=4)),
            ("@@ -0,0 +1,3 @@", Some(1..=3)),
            ("@@ -3,2 +2,0 @@", None),
            ("+@@ -3,2 +2,1 @@", None),
            ("--- a/x", None),
        ] {
            assert_eq!(new_lines(header.as_bytes()), lines, "{header}");
        }
    }
}
