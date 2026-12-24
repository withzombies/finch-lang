use super::*;
use std::collections::BTreeSet;
use std::fs;
use tempfile::TempDir;

fn checkout() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Copies the stamped files, starting with the last name.
fn copy() -> TempDir {
    let dir = TempDir::new().unwrap();
    for (name, path) in sources(&checkout()).unwrap().into_iter().rev() {
        let to = dir.path().join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(path, to).unwrap();
    }
    dir
}

#[test]
fn copies_in_different_directories_have_the_same_stamp() {
    let stamp = of(&checkout()).unwrap();
    assert_eq!(stamp.len(), 16);
    assert_eq!(of(copy().path()).unwrap(), stamp);
    assert_eq!(of(copy().path()).unwrap(), stamp);
}

#[test]
fn every_input_changes_the_stamp_and_other_files_do_not() {
    let dir = copy();
    let root = dir.path();
    let before = of(root).unwrap();
    for name in [
        "Cargo.lock",
        "Cargo.toml",
        "crates/finch-rt/Cargo.toml",
        "crates/finch-rt/build.rs",
        "crates/finch-rt/src/sched/worker.rs",
        "crates/finch-abi/src/lib.rs",
        "crates/finch-text/src/lib.rs",
    ] {
        let path = root.join(name);
        let old = fs::read(&path).unwrap();
        fs::write(&path, [&old[..], b"\n"].concat()).unwrap();
        assert_ne!(of(root).unwrap(), before, "{name}");
        fs::write(&path, old).unwrap();
        assert_eq!(of(root).unwrap(), before, "{name}");
    }

    let source = root.join("crates/finch-rt/src");
    fs::rename(source.join("trap.rs"), source.join("trap2.rs")).unwrap();
    assert_ne!(of(root).unwrap(), before, "a new name");
    fs::rename(source.join("trap2.rs"), source.join("trap.rs")).unwrap();

    fs::create_dir_all(root.join("crates/finch-rt/tests")).unwrap();
    fs::write(root.join("crates/finch-rt/tests/new.rs"), "").unwrap();
    fs::write(root.join("crates/finch-rt/README.md"), "").unwrap();
    fs::write(source.join(".lib.rs.swp"), "").unwrap();
    assert_eq!(of(root).unwrap(), before);
}

#[test]
fn kani_proofs_do_not_change_the_stamp() {
    let dir = copy();
    let root = dir.path();
    let before = of(root).unwrap();

    let rt_proofs = root.join("crates/finch-rt/src/kani_proofs");
    fs::create_dir_all(&rt_proofs).unwrap();
    fs::write(rt_proofs.join("new_proof.rs"), "// harness\n").unwrap();
    assert_eq!(of(root).unwrap(), before);

    fs::write(rt_proofs.join("new_proof.rs"), "// modified harness\n").unwrap();
    assert_eq!(of(root).unwrap(), before);

    let abi_proofs = root.join("crates/finch-abi/src/kani_proofs.rs");
    fs::write(&abi_proofs, "// root proof file\n").unwrap();
    assert_eq!(of(root).unwrap(), before);

    let prod = root.join("crates/finch-rt/src/lib.rs");
    let old = fs::read(&prod).unwrap();
    fs::write(&prod, [&old[..], b"\n"].concat()).unwrap();
    assert_ne!(of(root).unwrap(), before);
}

#[test]
fn a_missing_source_is_an_error_with_its_path() {
    let dir = copy();
    fs::remove_file(dir.path().join("Cargo.lock")).unwrap();
    let error = of(dir.path()).unwrap_err().to_string();
    assert!(error.contains("Cargo.lock"), "{error}");
}

/// Cargo.lock lists the dependencies of each package. Follow them from
/// `finch-rt` to every crate that has no source outside this workspace.
#[test]
fn the_stamp_covers_every_workspace_crate_in_the_runtime() {
    // Dependencies of its tests and of its build script are not in the archive.
    const NOT_LINKED: [&str; 2] = ["finch-runtime", "finch-stamp"];
    let lock = fs::read_to_string(checkout().join("Cargo.lock")).unwrap();
    let package = |name: &str| {
        lock.split("[[package]]")
            .find(|block| block.contains(&format!("\nname = \"{name}\"\n")))
            .filter(|block| !block.contains("\nsource = "))
    };
    let mut found = BTreeSet::new();
    let mut next = vec!["finch-rt".to_owned()];
    while let Some(name) = next.pop() {
        let Some(block) = package(&name) else {
            continue;
        };
        if NOT_LINKED.contains(&name.as_str()) || !found.insert(name) {
            continue;
        }
        let dependencies = block.split_once("dependencies = [").map_or("", |(_, d)| d);
        next.extend(
            dependencies
                .split('"')
                .skip(1)
                .step_by(2)
                .filter(|name| name.starts_with("finch"))
                .map(str::to_owned),
        );
    }
    assert_eq!(found, CRATES.map(String::from).into());
}
