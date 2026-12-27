//! Which exported facts of a module changed between two of its summaries.
//!
//! An importer is checked again exactly when the fingerprint of a summary it
//! depends on changes ([`ModuleSummary::invalidates_downstream`]). The reasons
//! name the part of the summary that differs, and the tests here pin which
//! source edits reach the fingerprint: signatures, enum cases, `Send` and
//! cycle facts, callback and exit summaries, associated types, templates and
//! the fingerprints of upstream modules.

use core::fmt;
use std::collections::BTreeMap;

use super::ModuleSummary;
use crate::ids::CallableKey;

/// Specific exported interface facet that caused downstream invalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidationReason {
    IdentityChanged,
    PublicTypeChanged(String),
    PublicFunctionChanged(String),
    PublicConstantChanged(String),
    TraitChanged(String),
    ConformanceChanged,
    GenericTemplateChanged(String),
}

impl fmt::Display for InvalidationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityChanged => f.write_str("module identity or dependencies changed"),
            Self::PublicTypeChanged(name) => {
                write!(
                    f,
                    "exported type `{name}` (fields, enum cases, or Send/cycle facts) changed"
                )
            }
            Self::PublicConstantChanged(name) => {
                write!(f, "exported constant `{name}` changed")
            }
            Self::PublicFunctionChanged(name) => write!(
                f,
                "exported function `{name}` (signature, callback summary, or exit summary) changed"
            ),
            Self::TraitChanged(name) => write!(f, "exported trait `{name}` changed"),
            Self::ConformanceChanged => f.write_str(
                "exported conformances, associated-type bindings, or witness methods changed",
            ),
            Self::GenericTemplateChanged(key) => {
                write!(f, "generic or trait-default template `{key}` changed")
            }
        }
    }
}

/// Outcome of comparing a new [`ModuleSummary`] with the one an earlier check
/// of the same module produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidationStatus {
    /// There is no earlier summary to compare with.
    Clean,
    /// Public interface fingerprint is identical (e.g. private function body edit
    /// with unchanged effects); downstream modules do NOT need re-checking.
    Unchanged,
    /// Public interface fingerprint changed; downstream modules MUST be re-checked.
    Invalidated { reasons: Vec<InvalidationReason> },
}

impl InvalidationStatus {
    /// Returns `true` if downstream importers must be invalidated and re-checked.
    pub fn invalidates_downstream(&self) -> bool {
        matches!(self, Self::Clean | Self::Invalidated { .. })
    }
}

/// Compares two summaries of one module and says whether its importers must
/// be checked again, and which exported facts changed.
pub fn classify_invalidation(
    previous: &ModuleSummary,
    current: &ModuleSummary,
) -> InvalidationStatus {
    if !current.invalidates_downstream(previous) {
        return InvalidationStatus::Unchanged;
    }

    let mut reasons = Vec::new();

    if previous.identity.format_version != current.identity.format_version
        || previous.identity.compiler_version != current.identity.compiler_version
        || previous.identity.abi_version != current.identity.abi_version
        || previous.identity.target != current.identity.target
        || previous.identity.dependency_fingerprints != current.identity.dependency_fingerprints
        || previous.identity.consulted_prelude_names != current.identity.consulted_prelude_names
    {
        reasons.push(InvalidationReason::IdentityChanged);
    }

    // Fields, defaults, enum cases, synthesized init/copy, Send/cycle facts.
    let types = changed(&previous.types, &current.types, |t| &t.name);
    reasons.extend(types.map(|name| InvalidationReason::PublicTypeChanged(name.clone())));
    let traits = changed(&previous.traits, &current.traits, |t| &t.name);
    reasons.extend(traits.map(|name| InvalidationReason::TraitChanged(name.clone())));

    let callable = |owner: &Option<String>, key: &CallableKey| match owner {
        Some(owner) => format!("{owner}.{key}"),
        None => key.to_string(),
    };
    // Signatures, labels, callback summaries, exit summaries.
    let functions = changed(&previous.functions, &current.functions, |f| {
        (&f.owner_type, &f.callable_key)
    });
    reasons.extend(
        functions
            .map(|(owner, key)| InvalidationReason::PublicFunctionChanged(callable(owner, key))),
    );

    let constants = changed(&previous.constants, &current.constants, |c| {
        (&c.owner_type, &c.name)
    });
    reasons.extend(constants.map(|(owner, name)| {
        InvalidationReason::PublicConstantChanged(match owner {
            Some(owner) => format!("{owner}.{name}"),
            None => name.clone(),
        })
    }));

    // Associated-type bindings, witness methods, synthesized flags.
    if previous.conformances != current.conformances {
        reasons.push(InvalidationReason::ConformanceChanged);
    }

    // Generic and trait-default body templates.
    let templates = changed(&previous.templates, &current.templates, |t| {
        (&t.owner_type, &t.callable_key, t.is_trait_default)
    });
    reasons.extend(
        templates.map(|(owner, key, _)| {
            InvalidationReason::GenericTemplateChanged(callable(owner, key))
        }),
    );

    InvalidationStatus::Invalidated { reasons }
}

/// Keys of the entries that are new or different, then of those that are gone.
fn changed<'a, T: PartialEq, K: Ord + 'a>(
    previous: &'a [T],
    current: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> impl Iterator<Item = K> {
    let index = |entries: &'a [T]| -> BTreeMap<K, &'a T> {
        entries.iter().map(|entry| (key(entry), entry)).collect()
    };
    let (mut old, new) = (index(previous), index(current));
    let mut keys = Vec::new();
    for (name, entry) in new {
        if old.remove(&name) != Some(entry) {
            keys.push(name);
        }
    }
    keys.into_iter().chain(old.into_keys())
}

#[cfg(test)]
mod tests {
    use finch_abi::SupportedTarget;

    use super::*;
    use crate::module_loader::{ExternalModuleSummary, ImportGraph, ModuleInput, PackageInput};
    use crate::{SemaConfig, check_package_for};

    const TARGET: SupportedTarget = SupportedTarget::MacOsArm64;

    /// The summary of the one-module package `name`, checked as a dependency is.
    fn summary_with(
        name: &str,
        source: &str,
        target: SupportedTarget,
        upstream: Vec<ExternalModuleSummary>,
        dependency_fingerprints: BTreeMap<String, u64>,
    ) -> ModuleSummary {
        let input = PackageInput {
            package_name: name.to_string(),
            root_module_name: name.to_string(),
            modules: vec![ModuleInput {
                name: name.to_string(),
                package_name: Some(name.to_string()),
                files: vec![(format!("{name}.finch"), source.to_string())],
            }],
            external_modules: upstream,
            packed_modules: Vec::new(),
        };
        let checked = check_package_for(&input, SemaConfig { target }, ImportGraph::Production);
        assert!(
            checked.is_ok(),
            "{name}: {:#?}",
            checked.diagnostics.diagnostics()
        );
        ModuleSummary::from_typed_package(
            &checked.package,
            checked.package.root_module,
            target,
            dependency_fingerprints,
        )
        .expect("a checked module has a summary")
    }

    fn summary(name: &str, source: &str) -> ModuleSummary {
        summary_with(name, source, TARGET, Vec::new(), BTreeMap::new())
    }

    /// The reasons for checking importers again after `previous` became `current`.
    fn reasons(name: &str, previous: &str, current: &str) -> Vec<InvalidationReason> {
        let status = classify_invalidation(&summary(name, previous), &summary(name, current));
        match status {
            InvalidationStatus::Invalidated { reasons } => reasons,
            InvalidationStatus::Unchanged | InvalidationStatus::Clean => Vec::new(),
        }
    }

    #[test]
    fn a_private_body_edit_keeps_the_fingerprint() {
        let v1 = r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func helper(_ a: Int) -> Int {
    return a + 1
}

pub func compute(_ p: Point) -> Int {
    return helper(p.x + p.y)
}
"#;
        let v2 = v1.replace("return a + 1", "let doubled = a + a\n    return doubled");
        assert_ne!(v1, v2);
        let (first, again, edited) = (
            summary("geom", v1),
            summary("geom", v1),
            summary("geom", &v2),
        );
        assert_eq!(first.identity.fingerprint, again.identity.fingerprint);
        assert_eq!(
            first.to_external_module_summary(),
            again.to_external_module_summary()
        );
        assert_eq!(first.identity.fingerprint, edited.identity.fingerprint);
        let status = classify_invalidation(&first, &edited);
        assert_eq!(status, InvalidationStatus::Unchanged);
        assert!(!status.invalidates_downstream());
        assert!(InvalidationStatus::Clean.invalidates_downstream());
    }

    const BASE: &str = r#"
pub enum Status {
    case ok
    case pending
}

pub struct Boxed {
    pub let value: Int
}

func privateStep(_ n: Int) -> Int {
    return n + 1
}

pub func run(_ b: Boxed) -> Int {
    return privateStep(b.value)
}

pub func apply(_ n: Int, _ f: (Int) -> Int) -> Int {
    return f(n)
}

pub func identity<T>(_ value: T) -> T {
    return value
}
"#;

    #[test]
    fn signature_enum_exit_callback_and_template_changes_reach_importers() {
        // An enum gains a case.
        let enum_added = BASE.replace("case pending", "case pending\n    case failed");
        let found = reasons("m", BASE, &enum_added);
        assert!(
            found.contains(&InvalidationReason::PublicTypeChanged("Status".to_string())),
            "{found:?}"
        );

        // A private helper starts parking, which changes the exit summary of `run`.
        let exit_changed = BASE.replace(
            "func privateStep(_ n: Int) -> Int {\n    return n + 1\n}",
            "func privateStep(_ n: Int) -> Int {\n    print(n)\n    return n + 1\n}",
        );
        let found = reasons("m", BASE, &exit_changed);
        assert!(
            found.iter().any(
                |r| matches!(r, InvalidationReason::PublicFunctionChanged(n) if n.contains("run"))
            ),
            "{found:?}"
        );

        // A callback is called twice instead of once, which changes its parameter summary.
        let callback_changed = BASE.replace("return f(n)", "let a = f(n)\n    return f(a)");
        let found = reasons("m", BASE, &callback_changed);
        assert!(
            found.iter().any(
                |r| matches!(r, InvalidationReason::PublicFunctionChanged(n) if n.contains("apply"))
            ),
            "{found:?}"
        );

        // The body of a generic function changes.
        let template_changed = BASE.replace(
            "pub func identity<T>(_ value: T) -> T {\n    return value\n}",
            "pub func identity<T>(_ value: T) -> T {\n    let copy = value\n    return copy\n}",
        );
        let found = reasons("m", BASE, &template_changed);
        assert!(
            found.iter().any(
                |r| matches!(r, InvalidationReason::GenericTemplateChanged(n) if n.contains("identity"))
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_constant_that_changes_its_value_reaches_importers() {
        let with_constant = |value: i32| {
            format!(
                "{BASE}\npub let limit = {value}\nimpl Boxed {{ pub static let most = {value} }}\n"
            )
        };
        let cases = [
            (BASE.to_string(), with_constant(1), 2),
            (with_constant(1), with_constant(1), 0),
            (with_constant(1), with_constant(2), 2),
        ];
        for (previous, current, expected) in cases {
            let found = reasons("m", &previous, &current);
            let changed = |name: &str| {
                found.contains(&InvalidationReason::PublicConstantChanged(name.into()))
            };
            let count = usize::from(changed("limit")) + usize::from(changed("Boxed.most"));
            assert_eq!(count, expected, "{found:?}");
        }
    }

    #[test]
    fn send_facts_and_associated_types_reach_importers() {
        // A struct gains a private class field and stops being `Send`.
        let send_v1 = r#"
pub class Node {
    pub var next: Node? = nil
}

pub struct Packet {
    pub let id: Int
}
"#;
        let send_v2 = send_v1.replace("pub let id: Int", "pub let id: Int\n    let owner: Node");
        let found = reasons("net", send_v1, &send_v2);
        assert!(
            found.contains(&InvalidationReason::PublicTypeChanged("Packet".to_string())),
            "{found:?}"
        );

        // The associated type `Item` of a conformance changes from Int to String.
        let assoc_v1 = r#"
pub trait Feed {
    associatedtype Item
    func peek() -> Item?
}

pub struct NumFeed {}

impl Feed for NumFeed {
    func peek() -> Int? {
        return .some(1)
    }
}
"#;
        let assoc_v2 = assoc_v1
            .replace("func peek() -> Int?", "func peek() -> String?")
            .replace(".some(1)", ".some(\"one\")");
        let found = reasons("feed", assoc_v1, &assoc_v2);
        assert!(
            found.contains(&InvalidationReason::ConformanceChanged),
            "{found:?}"
        );
    }

    #[test]
    fn the_target_and_the_compiler_version_are_part_of_the_identity() {
        let source = "pub func one() -> Int { 1 }\n";
        let mac = summary("util", source);
        let linux = summary_with(
            "util",
            source,
            SupportedTarget::LinuxArm64,
            Vec::new(),
            BTreeMap::new(),
        );
        let identity_changed = InvalidationStatus::Invalidated {
            reasons: vec![InvalidationReason::IdentityChanged],
        };
        assert_eq!(classify_invalidation(&mac, &linux), identity_changed);
        assert!(
            mac.verify_compatibility(SupportedTarget::LinuxArm64)
                .is_err()
        );

        let mut older = mac.clone();
        older.identity.compiler_version = "0.0.0-older".to_string();
        older.identity.fingerprint = older.recompute_fingerprint();
        assert_eq!(classify_invalidation(&older, &mac), identity_changed);

        // A stored summary whose text was edited no longer matches its fingerprint.
        let json = mac.to_json().expect("encode");
        let read = |json: &str| ModuleSummary::from_json(json).expect("decode");
        assert!(read(&json).verify_compatibility(TARGET).is_ok());
        let edited = json.replace("\"one\"", "\"two\"");
        assert_ne!(json, edited);
        assert!(read(&edited).verify_compatibility(TARGET).is_err());
    }

    #[test]
    fn an_importer_follows_the_fingerprint_of_what_it_imports() {
        let app_source = "import dep\npub func run() -> Int { return dep.compute(41) }\n";
        let app = |dep: &ModuleSummary| {
            let fingerprints = BTreeMap::from([("dep".to_string(), dep.identity.fingerprint)]);
            summary_with(
                "app",
                app_source,
                TARGET,
                vec![dep.to_external_module_summary()],
                fingerprints,
            )
        };

        let dep_v1 = summary(
            "dep",
            "func secret(_ n: Int) -> Int { return n + 1 }\npub func compute(_ n: Int) -> Int { return secret(n) }\n",
        );
        let app_v1 = app(&dep_v1);

        // A private edit upstream: the importer's summary is the same one.
        let dep_v2 = summary(
            "dep",
            "func secret(_ n: Int) -> Int { let tmp = n + 1\n return tmp }\npub func compute(_ n: Int) -> Int { return secret(n) }\n",
        );
        assert_eq!(
            classify_invalidation(&dep_v1, &dep_v2),
            InvalidationStatus::Unchanged
        );
        assert_eq!(
            classify_invalidation(&app_v1, &app(&dep_v2)),
            InvalidationStatus::Unchanged
        );

        // A public change upstream that the importer's own source does not
        // show: its summary differs only in the upstream fingerprint.
        let dep_v3 = summary(
            "dep",
            "pub func compute(_ n: Int) -> Int { return n + 1 }\npub func extra() -> Int { 2 }\n",
        );
        assert!(classify_invalidation(&dep_v1, &dep_v3).invalidates_downstream());
        assert_eq!(
            classify_invalidation(&app_v1, &app(&dep_v3)),
            InvalidationStatus::Invalidated {
                reasons: vec![InvalidationReason::IdentityChanged],
            }
        );
    }
}
