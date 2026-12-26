//! Step 6 of `finch publish`: compares the public declarations of a release
//! with those of the release before, and says which version fits them.
//!
//! Every build writes the listing into the `.meta` file of a library, as
//! [`finch_sema::api`] makes it. A line that is gone or different can break
//! a user. A new line cannot.

use std::path::Path;
use std::process::Command;

use finch_bindgen::version::Version;
use finch_sema::api::Listing;

use crate::manifest::{MANIFEST_FILE_NAME, RawManifest};

/// Whether a version that does not fit the changes stops `finch publish`.
/// RFC 0042, answer 121: it only warns for one release of Finch.
const REFUSES: bool = false;

/// How many declarations of one kind are printed.
const SHOWN: usize = 30;

/// What differs between two listings.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Differences {
    removed: Vec<(String, String)>,
    /// Name, the text before, and the text now.
    changed: Vec<(String, String, String)>,
    added: Vec<(String, String)>,
}

pub(crate) fn compare(before: &Listing, now: &Listing) -> Differences {
    let mut out = Differences::default();
    for (name, text) in before {
        match now.get(name) {
            None => out.removed.push((name.clone(), text.clone())),
            Some(new) if new != text => {
                out.changed.push((name.clone(), text.clone(), new.clone()));
            }
            Some(_) => {}
        }
    }
    let new = now.iter().filter(|(name, _)| !before.contains_key(*name));
    out.added = new.map(|(n, t)| (n.clone(), t.clone())).collect();
    out
}

impl Differences {
    fn breaks(&self) -> bool {
        !self.removed.is_empty() || !self.changed.is_empty()
    }

    fn print(&self) {
        let rest = |count: usize| {
            if count > SHOWN {
                eprintln!("             and {} more", count - SHOWN);
            }
        };
        for (name, text) in self.removed.iter().take(SHOWN) {
            eprintln!("     removed {name}  {text}");
        }
        rest(self.removed.len());
        for (name, was, text) in self.changed.iter().take(SHOWN) {
            eprintln!("     changed {name}  {text}\n         was {was}");
        }
        rest(self.changed.len());
        for (name, text) in self.added.iter().take(SHOWN) {
            eprintln!("       added {name}  {text}");
        }
        rest(self.added.len());
    }

    /// What is wrong with `version` as the release after `before`. From 1.0
    /// on, a declaration that is gone or different needs a new first number,
    /// and a new declaration needs more than a new last number.
    fn finding(&self, before: &Version, version: &Version) -> Option<String> {
        if before.series() == 0 {
            return None;
        }
        if self.breaks() && version.series() == before.series() {
            let (what, text) = match (self.removed.first(), self.changed.first()) {
                (Some((_, text)), _) => ("removes", text),
                (None, Some((_, text, _))) => ("changes", text),
                (None, None) => return None,
            };
            let more = match self.removed.len() + self.changed.len() - 1 {
                0 => String::new(),
                1 => ", and one more declaration is removed or changed".to_owned(),
                n => format!(", and {n} more declarations are removed or changed"),
            };
            let least = before.next_series();
            return Some(format!(
                "{version} {what} `{text}`, which {before} had{more}\n  = help: a release that can break its users is {least}. Write that in finch.toml, or keep the declarations"
            ));
        }
        let least = before.next_adding();
        let (_, text) = self.added.first()?;
        (*version < least).then(|| {
            let more = match self.added.len() - 1 {
                0 => String::new(),
                1 => ", and one more declaration".to_owned(),
                n => format!(", and {n} more declarations"),
            };
            format!(
                "{version} adds `{text}`{more}, which {before} did not have\n  = help: write {least} in finch.toml. A project that asks for {version} could get {before} with the same promise, and would not build"
            )
        })
    }
}

/// The listings of the packages of a repository, read from the folder that
/// a build or a check of its files wrote them to.
fn listings(files: &Path, metas: &str) -> Result<Listing, String> {
    #[derive(serde::Deserialize)]
    struct Meta {
        #[serde(default)]
        api: Listing,
    }
    let root =
        RawManifest::from_path(&files.join(MANIFEST_FILE_NAME)).map_err(|e| e.to_string())?;
    let members = root.workspace.iter().flat_map(|w| w.members.iter());
    let folders = members.map(|m| files.join(m)).chain([files.to_path_buf()]);
    let mut all = Listing::new();
    for folder in folders {
        let Ok(manifest) = RawManifest::from_path(&folder.join(MANIFEST_FILE_NAME)) else {
            continue;
        };
        let Some(package) = manifest.package else {
            continue;
        };
        let path = files.join(metas).join(format!("{}.meta", package.name));
        // A package without a library has no such file.
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let meta: Meta =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        all.extend(meta.api);
    }
    Ok(all)
}

/// Compares the release in `now`, which was built there, with the files of
/// the release before in `was`. Prints what differs. The error is a version
/// that does not fit, once [`REFUSES`] is set.
pub(crate) fn check(
    finch: &Path,
    was: &Path,
    now: &Path,
    before: &Version,
    version: &Version,
) -> Result<(), String> {
    let cannot = |why: String| {
        eprintln!("note: the public declarations are not compared with {before}: {why}");
        Ok(())
    };
    let mut check = Command::new(finch);
    check.arg("check").current_dir(was);
    if was.join(MANIFEST_FILE_NAME).is_file()
        && let Ok(manifest) = RawManifest::from_path(&was.join(MANIFEST_FILE_NAME))
        && manifest.workspace.is_some()
    {
        check.arg("--workspace");
    }
    match check.output() {
        Ok(output) if output.status.success() => {}
        Ok(_) => return cannot("`finch check` fails for it with this Finch".to_owned()),
        Err(error) => return cannot(format!("cannot start `finch check`: {error}")),
    }
    let old = match listings(was, "target/debug/deps/check") {
        Ok(old) => old,
        Err(why) => return cannot(why),
    };
    let new = listings(now, "target/debug/deps")?;
    let differences = compare(&old, &new);
    if differences == Differences::default() {
        eprintln!("    Compared {version} with {before}: the public declarations are the same");
        return Ok(());
    }
    eprintln!("    Compared {version} with {before}");
    differences.print();
    match differences.finding(before, version) {
        Some(finding) if REFUSES => Err(finding),
        Some(finding) => {
            eprintln!(
                "warning: {finding}\n  = note: the next release of Finch refuses to publish this"
            );
            Ok(())
        }
        None if before.series() == 0 && differences.breaks() => {
            eprintln!(
                "note: a release before 1.0 promises nothing, so {version} may follow {before}. Its users find out when they build"
            );
            Ok(())
        }
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(lines: &[(&str, &str)]) -> Listing {
        let pairs = lines
            .iter()
            .map(|(n, t)| ((*n).to_owned(), (*t).to_owned()));
        pairs.collect()
    }

    fn finding(before: &[(&str, &str)], now: &[(&str, &str)], versions: (&str, &str)) -> String {
        let differences = compare(&listing(before), &listing(now));
        let (was, is) = (Version::parse(versions.0), Version::parse(versions.1));
        let (Ok(was), Ok(is)) = (was, is) else {
            return "not a version".to_owned();
        };
        differences.finding(&was, &is).unwrap_or_default()
    }

    const PLUME: (&str, &str) = ("feathers.plume()", "func plume() -> String");
    const DOWN: (&str, &str) = ("feathers.down()", "func down() -> Int");

    #[test]
    fn a_version_fits_what_changed() {
        // Something gone or different needs a new first number.
        let gone = finding(&[PLUME, DOWN], &[DOWN], ("1.2.0", "1.3.0"));
        assert!(gone.starts_with("1.3.0 removes `func plume() -> String`, which 1.2.0 had\n"));
        assert!(gone.contains("can break its users is 2.0.0"), "{gone}");
        let other = [("feathers.plume()", "func plume() -> Int")];
        let changed = finding(&[PLUME, DOWN], &other, ("1.2.0", "1.2.1"));
        assert!(changed.contains("removes `func down() -> Int`, which 1.2.0 had, and one more"));
        assert_eq!(finding(&[PLUME], &[DOWN], ("1.2.0", "2.0.0")), "");
        // Something new needs more than a new last number.
        let added = finding(&[PLUME], &[PLUME, DOWN], ("1.2.0", "1.2.1"));
        assert!(added.starts_with("1.2.1 adds `func down() -> Int`, which 1.2.0 did not have\n"));
        assert!(added.contains("write 1.3.0 in finch.toml"), "{added}");
        assert_eq!(finding(&[PLUME], &[PLUME, DOWN], ("1.2.0", "1.3.0")), "");
        assert_eq!(finding(&[PLUME], &[PLUME], ("1.2.0", "1.2.1")), "");
        // Before 1.0 a version promises nothing.
        assert_eq!(finding(&[PLUME, DOWN], &[DOWN], ("0.2.0", "0.2.1")), "");
        assert_eq!(finding(&[PLUME, DOWN], &[DOWN], ("0.9.0", "1.0.0")), "");
    }
}
