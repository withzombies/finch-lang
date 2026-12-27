//! One directory rule shared by module loading in the compiler, the build
//! tool and the editor, by source enumeration and by fmt.
use super::include_source_dir;

pub(super) fn in_scope(name: &[u8], library_root: bool) -> bool {
    match name {
        [b'.', ..] | b"target" => false,
        b"bin" => !library_root,
        _ => true,
    }
}

// Seven bytes cover every reserved component and a one-byte extension.
// Unknown bytes are allowed here. Directory walkers separately require a
// UTF-8 file name before handing a component to this predicate.
#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::module_loader::directory::include_source_dir)
)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(not(kani), test)]
fn proof_directory_scope_contract() {
    #[cfg(kani)]
    {
        let bytes: [u8; 7] = kani::any();
        let len = usize::from(kani::any::<u8>()) % 8;
        let name = &bytes[..len];
        let root = kani::any();
        let included = include_source_dir(name, root);
        kani::cover!(root && name == b"bin" && !included, "root binary tree");
        kani::cover!(!root && name == b"bin" && included, "nested module");
        kani::cover!(name == b"target" && !included, "output directory");
        kani::cover!(name == b"targets" && included, "similar source name");
        kani::cover!(name == b".cache" && !included, "hidden directory");
    }
    #[cfg(not(kani))]
    for name in ["bin", "bin2", "target", "targets", ".cache", "Ｂ", ""] {
        for root in [true, false] {
            assert_eq!(
                include_source_dir(name.as_bytes(), root),
                in_scope(name.as_bytes(), root)
            );
        }
    }
}

// Selecting just a library can remove exactly one root relative to the
// whole-package walk. It must never include an otherwise skipped subtree.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(not(kani), test)]
fn proof_library_scope_difference() {
    #[cfg(kani)]
    {
        let bytes: [u8; 7] = kani::any();
        let len = usize::from(kani::any::<u8>()) % 8;
        compare_walks(&bytes[..len]);
    }
    #[cfg(not(kani))]
    for name in ["bin", "bin2", "target", ".cache", "目标"] {
        compare_walks(name.as_bytes());
    }
}

fn compare_walks(name: &[u8]) {
    let library = include_source_dir(name, true);
    let all = include_source_dir(name, false);
    assert!(
        !library || all,
        "a library source was lost in the package walk"
    );
    assert!(
        (all && !library) == (name == b"bin"),
        "incorrect binary directory scope"
    );
    if name == b"target" || name.first() == Some(&b'.') {
        assert!(!all, "build output or hidden directory included");
    }
    #[cfg(kani)]
    {
        kani::cover!(all && !library, "binary subtree excluded from library");
        kani::cover!(all && library && name == b"bin2", "ordinary subtree");
        kani::cover!(
            !all && !library && name == b"target",
            "build output skipped by both"
        );
    }
}
