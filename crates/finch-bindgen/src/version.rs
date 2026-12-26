//! The version of a package or a release, such as `0.3.1`.
//!
//! A release of a repository is the tag `v` plus its version. Versions follow
//! Semantic Versioning 2.0.0, without build metadata, which a tag cannot carry
//! in a useful way.

use core::cmp::Ordering;
use core::fmt;

/// A checked version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(semver::Version);

impl Version {
    /// Reads `0.3.1` or `1.0.0-rc.1`. The error says what is wrong.
    pub fn parse(text: &str) -> Result<Self, String> {
        let wrong = |why: &str| {
            format!(
                "`{text}` is not a version: {why}. A version has three numbers, as in `0.3.1`, and may end in a part such as `-rc.1`"
            )
        };
        let version = semver::Version::parse(text).map_err(|error| wrong(&error.to_string()))?;
        if !version.build.is_empty() {
            return Err(wrong("it must not have a `+` part"));
        }
        Ok(Self(version))
    }

    /// Reads the name of a tag. Only `v0.3.1` and the like are releases.
    pub fn of_tag(tag: &str) -> Option<Self> {
        Self::parse(tag.strip_prefix('v')?).ok()
    }

    /// The tag of this release.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }

    /// Whether this is a test release such as `1.0.0-rc.1`. Nothing chooses
    /// one unless somebody names it.
    pub fn is_pre(&self) -> bool {
        !self.0.pre.is_empty()
    }

    /// The first number. Releases with different ones may break each other.
    /// Before `1.0.0` nothing is promised, so all of them count as one series.
    pub fn series(&self) -> u64 {
        self.0.major
    }

    /// Whether a program that needs `least` can be built with this release.
    pub fn satisfies(&self, least: &Self) -> bool {
        self.series() == least.series() && self.cmp(least) != Ordering::Less
    }
}

impl Version {
    /// The first release that may break the users of this one: `2.0.0` after `1.4.2`.
    pub fn next_series(&self) -> Self {
        Self(semver::Version::new(self.0.major.saturating_add(1), 0, 0))
    }

    /// The first release that may add to this one: `1.5.0` after `1.4.2`.
    pub fn next_adding(&self) -> Self {
        let minor = self.0.minor.saturating_add(1);
        Self(semver::Version::new(self.0.major, minor, 0))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_full_versions_are_read() {
        for text in ["0.3.1", "1.0.0", "10.20.30", "1.0.0-rc.1", "0.0.0"] {
            assert_eq!(Version::parse(text).unwrap().to_string(), text);
        }
        for text in [
            "banana",
            "",
            "1",
            "0.3",
            "v0.3.1",
            "1.0.0+linux",
            "01.0.0",
            "1.0.0 ",
            "=1.0.0",
        ] {
            let error = Version::parse(text).unwrap_err();
            assert!(error.contains("is not a version"), "{error}");
        }
    }

    #[test]
    fn a_release_tag_begins_with_v() {
        assert_eq!(Version::of_tag("v0.3.1").unwrap().tag(), "v0.3.1");
        for tag in ["0.3.1", "v0.3", "nightly", "sparrow/v0.3.1", "vv1.0.0"] {
            assert!(Version::of_tag(tag).is_none(), "{tag}");
        }
    }

    #[test]
    fn the_first_number_says_what_fits() {
        let v = |text: &str| Version::parse(text).unwrap();
        assert!(v("0.9.0").satisfies(&v("0.1.0")));
        assert!(v("1.2.0").satisfies(&v("1.1.5")));
        assert!(v("1.1.5").satisfies(&v("1.1.5")));
        assert!(!v("1.1.4").satisfies(&v("1.1.5")));
        assert!(!v("2.0.0").satisfies(&v("1.1.5")));
        assert!(!v("1.0.0").satisfies(&v("0.9.0")));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert!(v("1.0.0-rc.1").is_pre() && !v("1.0.0").is_pre());
    }
}
