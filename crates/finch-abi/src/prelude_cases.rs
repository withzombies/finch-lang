//! The cases of the prelude enums that the compiler or the runtime builds or
//! tests, in the order of their declaration. The tag of a case is its
//! position, and for several of these enums the runtime returns that tag as
//! the status of a call (see [`crate::status`]).
//!
//! The prelude declares the enums themselves. A test of `finch-sema` compares
//! every list here with the declaration, so a case cannot move in one place
//! only. `Optional` and `Result` have their two tags as constants.

/// The tags of the cases of `Optional` and `Result`, for lowering and for the
/// lints that look at a checked pattern.
pub const OPT_NONE_TAG: u32 = 0;
pub const OPT_SOME_TAG: u32 = 1;
pub const RES_OK_TAG: u32 = 0;
pub const RES_ERR_TAG: u32 = 1;

/// One case of a prelude enum.
pub trait PreludeCase: Copy + 'static {
    /// The enum that declares the case.
    const OWNER: PreludeEnum;
    /// Every case, in the order of the declaration.
    const ALL: &'static [Self];
    /// The name of the case in a program.
    fn name(self) -> &'static str;
    /// The discriminant of the case.
    fn tag(self) -> u32;
    /// The case with this discriminant.
    fn from_tag(tag: u32) -> Option<Self> {
        Self::ALL.get(usize::try_from(tag).ok()?).copied()
    }
}

macro_rules! prelude_enums {
    ($($(#[$doc:meta])* $owner:ident: $ty:ident { $($case:ident = $text:literal),+ $(,)? })+) => {
        /// A prelude enum whose cases this module lists.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum PreludeEnum {
            $($(#[$doc])* $owner,)+
        }

        impl PreludeEnum {
            /// Every listed enum.
            pub const ALL: &'static [Self] = &[$(Self::$owner),+];

            /// The name of the declaration.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$owner => stringify!($owner),)+
                }
            }

            /// The names of the cases. The tag of each is its position.
            pub const fn case_names(self) -> &'static [&'static str] {
                match self {
                    $(Self::$owner => &[$($text),+],)+
                }
            }
        }

        $(
            #[doc = concat!("The cases of `", stringify!($owner), "`.")]
            #[repr(u32)]
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            pub enum $ty {
                $(#[doc = concat!("`.", $text, "`")] $case,)+
            }

            impl $ty {
                /// The name of the case in a program.
                pub const fn name(self) -> &'static str {
                    match self {
                        $(Self::$case => $text,)+
                    }
                }

                /// The discriminant of the case.
                pub const fn tag(self) -> u32 {
                    self as u32
                }
            }

            impl PreludeCase for $ty {
                const OWNER: PreludeEnum = PreludeEnum::$owner;
                const ALL: &'static [Self] = &[$(Self::$case),+];

                fn name(self) -> &'static str {
                    self.name()
                }

                fn tag(self) -> u32 {
                    self.tag()
                }
            }
        )+
    };
}

prelude_enums! {
    /// Whether a record held a key.
    Field: FieldCase { Missing = "missing", Present = "present" }
    /// A Unicode normalization form. The runtime receives the tag.
    NormalizationForm: NormalizationFormCase {
        Nfc = "nfc",
        Nfd = "nfd",
        Nfkc = "nfkc",
        Nfkd = "nfkd",
    }
    /// The result of a comparison.
    Ordering: OrderingCase { Less = "less", Equal = "equal", Greater = "greater" }
    /// An error of an encoder. The runtime returns the tag.
    EncodeError: EncodeErrorCase {
        Failed = "failed",
        AmbiguousNull = "ambiguousNull",
        UnsupportedName = "unsupportedName",
    }
    /// An error of a decoder. The runtime returns the tag.
    DecodeError: DecodeErrorCase {
        MissingKey = "missingKey",
        UnknownKey = "unknownKey",
        DuplicateKey = "duplicateKey",
        InvalidValue = "invalidValue",
    }
    /// An error of `json.encode` or `json.decode`.
    JsonError: JsonErrorCase {
        InvalidSyntax = "invalidSyntax",
        MissingKey = "missingKey",
        UnknownKey = "unknownKey",
        DuplicateKey = "duplicateKey",
        InvalidValue = "invalidValue",
        AmbiguousNull = "ambiguousNull",
    }
    /// An error of a file, a socket or a reader. The runtime returns the tag.
    IOError: IOErrorCase {
        Closed = "closed",
        Unsupported = "unsupported",
        NotFound = "notFound",
        Other = "other",
        LimitExceeded = "limitExceeded",
    }
    /// Why a service did not answer.
    ServiceError: ServiceErrorCase {
        Unavailable = "unavailable",
        Closed = "closed",
        OutcomeUnknown = "outcomeUnknown",
    }
    /// Why a service did not start.
    StartupError: StartupErrorCase { Service = "service", Initialization = "initialization" }
    /// A deadline that passed, or the error of the work under it.
    TimeoutError: TimeoutErrorCase { Expired = "expired", Operation = "operation" }
    /// A cancellation by a handle, or the error of the work under it.
    CancellationError: CancellationErrorCase { Cancelled = "cancelled", Operation = "operation" }
    /// Whether a permit was free.
    PermitAttempt: PermitAttemptCase { Granted = "granted", Busy = "busy" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agrees<C: PreludeCase + PartialEq + core::fmt::Debug>() {
        let names = C::OWNER.case_names();
        assert_eq!(C::ALL.len(), names.len());
        for (index, (case, name)) in C::ALL.iter().zip(names).enumerate() {
            assert_eq!(case.name(), *name);
            assert_eq!(case.tag() as usize, index);
            assert_eq!(C::from_tag(case.tag()), Some(*case));
        }
        assert_eq!(C::from_tag(names.len() as u32), None);
    }

    #[test]
    fn a_tag_is_the_position_of_its_case() {
        agrees::<FieldCase>();
        agrees::<NormalizationFormCase>();
        agrees::<OrderingCase>();
        agrees::<EncodeErrorCase>();
        agrees::<DecodeErrorCase>();
        agrees::<JsonErrorCase>();
        agrees::<IOErrorCase>();
        agrees::<ServiceErrorCase>();
        agrees::<StartupErrorCase>();
        agrees::<TimeoutErrorCase>();
        agrees::<CancellationErrorCase>();
        agrees::<PermitAttemptCase>();
        assert_eq!(PreludeEnum::ALL.len(), 12);
        assert_eq!(PreludeEnum::IOError.name(), "IOError");
    }
}
