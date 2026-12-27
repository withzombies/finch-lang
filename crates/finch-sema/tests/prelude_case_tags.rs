//! `finch_abi::prelude_cases` lists the cases of the prelude enums that the
//! compiler and the runtime build and test by tag. The prelude declares the
//! enums. A case that moves, or changes its name, in one place only would
//! make a program see another error than the runtime reported.

#![allow(clippy::expect_used, clippy::panic)]

use finch_abi::prelude_cases::*;
use finch_sema::check_source;
use finch_sema::hir::HirEnum;

fn seeded() -> Vec<HirEnum> {
    let sema = check_source("empty.finch", "func main() {}\n");
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    sema.package.prelude_enums
}

fn declaration(seeded: &[HirEnum], of: PreludeEnum) -> &HirEnum {
    let mut found = seeded.iter().filter(|decl| decl.name == of.name());
    let decl = found.next();
    let decl = decl.unwrap_or_else(|| panic!("the prelude has no {}", of.name()));
    assert!(found.next().is_none(), "two enums named {}", of.name());
    decl
}

#[test]
fn every_listed_enum_has_the_seeded_cases_in_order() {
    let seeded = seeded();
    for &of in PreludeEnum::ALL {
        let decl = declaration(&seeded, of);
        let names: Vec<_> = decl.cases.iter().map(|case| case.name.as_str()).collect();
        assert_eq!(names, of.case_names(), "{}", of.name());
        for (index, case) in decl.cases.iter().enumerate() {
            assert_eq!(case.tag as usize, index, "{}.{}", of.name(), case.name);
        }
    }
}

fn tags_agree<C: PreludeCase>(seeded: &[HirEnum]) -> usize {
    let decl = declaration(seeded, C::OWNER);
    assert_eq!(decl.cases.len(), C::ALL.len(), "{}", decl.name);
    for (case, seeded) in C::ALL.iter().zip(&decl.cases) {
        assert_eq!(case.name(), seeded.name, "{}", decl.name);
        assert_eq!(case.tag(), seeded.tag, "{}.{}", decl.name, seeded.name);
    }
    1
}

#[test]
fn the_tag_of_every_case_is_its_seeded_index() {
    let seeded = seeded();
    let checked = tags_agree::<FieldCase>(&seeded)
        + tags_agree::<NormalizationFormCase>(&seeded)
        + tags_agree::<OrderingCase>(&seeded)
        + tags_agree::<EncodeErrorCase>(&seeded)
        + tags_agree::<DecodeErrorCase>(&seeded)
        + tags_agree::<JsonErrorCase>(&seeded)
        + tags_agree::<IOErrorCase>(&seeded)
        + tags_agree::<SendErrorCase>(&seeded)
        + tags_agree::<ServiceErrorCase>(&seeded)
        + tags_agree::<StartupErrorCase>(&seeded)
        + tags_agree::<TimeoutErrorCase>(&seeded)
        + tags_agree::<CancellationErrorCase>(&seeded)
        + tags_agree::<PermitAttemptCase>(&seeded);
    // A new enum in the table needs a line above.
    assert_eq!(checked, PreludeEnum::ALL.len());
}

/// The runtime returns these codes, and generated code stores them as tags.
#[test]
fn the_status_codes_of_the_runtime_are_seeded_tags() {
    use finch_abi::status::*;
    let seeded = seeded();
    let tag = |of: PreludeEnum, name: &str| {
        let decl = declaration(&seeded, of);
        let case = decl.cases.iter().find(|case| case.name == name);
        i64::from(
            case.unwrap_or_else(|| panic!("no {}.{name}", decl.name))
                .tag,
        )
    };
    for (code, name) in [
        (IO_ERROR_CLOSED, "closed"),
        (IO_ERROR_UNSUPPORTED, "unsupported"),
        (IO_ERROR_NOT_FOUND, "notFound"),
        (IO_ERROR_OTHER, "other"),
        (IO_ERROR_LIMIT_EXCEEDED, "limitExceeded"),
    ] {
        assert_eq!(i64::from(code), tag(PreludeEnum::IOError, name), "{name}");
    }
    let decode = PreludeEnum::DecodeError;
    assert_eq!(
        i64::from(CODEC_DECODE_UNKNOWN_KEY),
        tag(decode, "unknownKey")
    );
    assert_eq!(
        i64::from(CODEC_DECODE_INVALID_VALUE),
        tag(decode, "invalidValue")
    );
    assert_eq!(
        i64::from(CODEC_ENCODE_FAILED),
        tag(PreludeEnum::EncodeError, "failed")
    );
    assert_eq!(
        i64::from(CODEC_PARSE_SYNTAX),
        tag(PreludeEnum::JsonError, "invalidSyntax")
    );
    for (code, name) in [
        (NORMALIZATION_NFC, "nfc"),
        (NORMALIZATION_NFD, "nfd"),
        (NORMALIZATION_NFKC, "nfkc"),
        (NORMALIZATION_NFKD, "nfkd"),
    ] {
        assert_eq!(
            i64::from(code),
            tag(PreludeEnum::NormalizationForm, name),
            "{name}"
        );
    }
}
