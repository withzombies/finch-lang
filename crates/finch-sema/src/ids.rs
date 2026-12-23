//! Canonical semantic identifiers, well-known standard/prelude declaration IDs,
//! and ordered-label callable keys (`guide/src/functions-and-closures.md`, `guide/src/stdlib/prelude.md`).

use core::fmt;

use serde::{Deserialize, Serialize};

macro_rules! define_sema_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
        pub struct $name(pub u32);

        impl $name {
            /// Creates a typed identifier from a raw `u32`.
            pub const fn new(raw: u32) -> Self {
                Self(raw)
            }

            /// Returns the underlying `u32` value.
            pub const fn raw(self) -> u32 {
                self.0
            }

            /// Returns the index as `usize`.
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
    };
}

define_sema_id!(
    /// Unique identifier for a Finch package (including built-in `std` and external Rust crates).
    PackageId,
    "pkg#"
);
define_sema_id!(
    /// Unique identifier for a Finch module (one directory or single-file root).
    ModuleId,
    "mod#"
);
define_sema_id!(
    /// Canonical identifier for any named declaration (function, method, struct,
    /// class, enum, trait, associated type, type alias, module binding, or init).
    ///
    /// Compiler-recognized prelude and standard library declarations are checked
    /// strictly by [`DefId`], never by bare source name (`guide/src/stdlib/prelude.md`).
    DefId,
    "def#"
);
define_sema_id!(
    /// Unique identifier for a local variable, parameter, pattern binding, or
    /// `par let` slot within a single [`HirFunction`](crate::hir::HirFunction).
    LocalId,
    "local#"
);
define_sema_id!(
    /// Unique identifier for a generic type parameter (`T`, `E`, `C`, ...).
    TypeParamId,
    "tp#"
);
define_sema_id!(
    /// Unique identifier for a trait conformance (`impl Trait for Type` or synthesized).
    ConformanceId,
    "conf#"
);
define_sema_id!(
    /// Unique identifier for a closure expression within a function or module.
    ClosureId,
    "closure#"
);

impl PackageId {
    /// Reserved package ID for the Finch standard library and prelude.
    pub const STD: Self = Self(0);
    /// Default package ID for the user root package being compiled.
    pub const ROOT: Self = Self(1);
}

impl ModuleId {
    /// Reserved module ID for the Finch prelude (`std.prelude`).
    pub const PRELUDE: Self = Self(0);
    /// Reserved module ID for standard library `tasks`.
    pub const STD_TASKS: Self = Self(1);
    /// Reserved module ID for standard library `sync`.
    pub const STD_SYNC: Self = Self(2);
    /// Reserved module ID for standard library `streams`.
    pub const STD_STREAMS: Self = Self(3);
    /// Reserved module ID for standard library `json`.
    pub const STD_JSON: Self = Self(4);
    // Slot 5 reserved (retired legacy `Tiny` codec).
    /// Reserved module ID for standard library `io`.
    pub const STD_IO: Self = Self(6);
    /// Reserved module ID for standard library `time`.
    pub const STD_TIME: Self = Self(7);
    /// Reserved module ID for standard library `math`.
    pub const STD_MATH: Self = Self(8);
    /// Reserved module ID for standard library `strings`.
    pub const STD_STRINGS: Self = Self(9);
    /// Reserved module ID for standard library `collections`.
    pub const STD_COLLECTIONS: Self = Self(10);
    /// Reserved module ID for standard library `codec`.
    pub const STD_CODEC: Self = Self(11);
    /// Reserved module ID for standard library `toml`.
    pub const STD_TOML: Self = Self(12);
    /// Reserved module ID for standard library `asn1`.
    pub const STD_ASN1: Self = Self(13);
    /// Reserved module ID for standard library `encoding`.
    pub const STD_ENCODING: Self = Self(14);
    /// Reserved module ID for standard library `bytes`.
    pub const STD_BYTES: Self = Self(15);
    /// Reserved module ID for standard library `mem`.
    pub const STD_MEM: Self = Self(16);
    /// Reserved module ID for standard library `iter`.
    pub const STD_ITER: Self = Self(17);
    /// Reserved module ID for standard library `bignum`.
    pub const STD_BIGNUM: Self = Self(18);
    /// Reserved module ID for standard library `datetime`.
    pub const STD_DATETIME: Self = Self(19);
    /// Reserved module ID for standard library `log`.
    pub const STD_LOG: Self = Self(20);
    /// Reserved module ID for standard library `trace`.
    pub const STD_TRACE: Self = Self(21);
    /// Reserved module ID for standard library `fs`.
    pub const STD_FS: Self = Self(22);
    /// Reserved module ID for standard library `tempfile`.
    pub const STD_TEMPFILE: Self = Self(23);
    /// Reserved module ID for standard library `watch`.
    pub const STD_WATCH: Self = Self(24);
    /// Reserved module ID for standard library `hash`.
    pub const STD_HASH: Self = Self(25);
    /// Reserved module ID for standard library `crypto`.
    pub const STD_CRYPTO: Self = Self(26);
    /// Reserved module ID for standard library `compress`.
    pub const STD_COMPRESS: Self = Self(27);
    /// Reserved module ID for standard library `regex`.
    pub const STD_REGEX: Self = Self(28);
    /// Reserved module ID for standard library `sqlite`.
    pub const STD_SQLITE: Self = Self(29);
    /// Reserved module ID for standard library `http`.
    pub const STD_HTTP: Self = Self(30);
    /// Reserved module ID for standard library `redis`.
    pub const STD_REDIS: Self = Self(31);
    /// Reserved module ID for standard library `postgres`.
    pub const STD_POSTGRES: Self = Self(32);
    /// Reserved module ID for standard library `sql`.
    pub const STD_SQL: Self = Self(33);
    /// Reserved module ID for standard library `mysql`.
    pub const STD_MYSQL: Self = Self(34);
    /// Reserved module ID for standard library `tls`.
    pub const STD_TLS: Self = Self(35);
    /// Reserved module ID for standard library `process`.
    pub const STD_PROCESS: Self = Self(36);
    /// Reserved module ID for standard library `uri`.
    pub const STD_URI: Self = Self(37);
    /// Reserved module ID for standard library `cli`.
    pub const STD_CLI: Self = Self(38);
    /// Reserved module ID for standard library `fmt`.
    pub const STD_FMT: Self = Self(39);
    /// Reserved module ID for standard library `term`.
    pub const STD_TERM: Self = Self(40);
    pub const STD_RANGES: Self = Self(50);
    pub const STD_ENDIAN: Self = Self(51);
    pub const STD_RANDOM: Self = Self(52);
    pub const STD_UUID: Self = Self(53);
    /// Bit operations on machine integers.
    pub const STD_BITS: Self = Self(42);
    /// Immutable numeric IP addresses, prefixes and socket endpoints.
    pub const STD_IP: Self = Self(43);
    /// System name service and explicit DNS queries.
    pub const STD_DNS: Self = Self(44);
    /// Lexical operations on POSIX paths.
    pub const STD_PATH: Self = Self(45);
    /// Single-command argument splitting, quoting and joining.
    pub const STD_SHLEX: Self = Self(46);
    pub const STD_ARCHIVE: Self = Self(56);
    pub const STD_TAR: Self = Self(57);
    pub const STD_ZIP: Self = Self(58);
    pub const STD_WEBSOCKET: Self = Self(59);
    /// Database and protocol connections that tasks share.
    pub const STD_CONNECTIONS: Self = Self(60);
    /// First module ID allocated to user/imported modules.
    pub const FIRST_USER: u32 = 64;
}

// The numeric IDs are part of the compiler's module metadata. Keep the
// sparse mapping explicit and derive both directions from the same list.
macro_rules! well_known {
    ($($name:ident = $id:literal,)+) => {
        /// Prelude and standard library declarations recognized by canonical
        /// [`DefId`] identity, even when another declaration has the same name.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[repr(u32)]
        pub enum WellKnown {
            $($name = $id,)+
        }

        impl WellKnown {
            /// Reserved slots and user declarations have no built-in meaning.
            pub const fn from_def_id(id: DefId) -> Option<Self> {
                match id.raw() {
                    $($id => Some(Self::$name),)+
                    _ => None,
                }
            }

            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$name,)+];
        }
    };
}

well_known! {
    // ---- Prelude functions ----
    Print = 1,
    Assert = 2,
    Precondition = 3,
    Scoped = 4,
    ScopedAcquire = 5,
    WithScope = 6,

    // ---- Core traits ----
    Send = 10,
    Drop = 11,
    Cursor = 12,
    Iterable = 13,
    Encode = 14,
    Encoder = 15,
    Decode = 16,
    Decoder = 17,
    RecordDecoder = 18,
    Debug = 19,
    Display = 20,
    Equatable = 21,
    Hashable = 22,
    Comparable = 23,

    // ---- Core types ----
    Optional = 30,
    Result = 31,
    Never = 32,
    Field = 33,
    Range = 34,
    ClosedRange = 35,
    Utf8View = 36,
    ScalarView = 37,
    UnicodeScalar = 38,
    NormalizationForm = 39,
    EncodeError = 40,
    DecodeError = 41,
    Ordering = 42,
    Hasher = 43,

    // ---- Concurrency, sync & I/O types ----
    Atomic = 50,
    Mutex = 51,
    Semaphore = 52,
    Service = 53,
    ServiceError = 54,
    StartupError = 55,
    Scope = 56,
    Channel = 57,
    SendError = 58,
    Cancellation = 59,
    TimeoutError = 60,
    CancellationError = 61,
    Socket = 62,
    File = 63,
    Reader = 64,
    IOError = 65,
    JsonError = 66,
    PermitAttempt = 67,
    // `time.Duration`, which Finch code declares and native calls accept.
    Duration = 68,

    // ---- Well-known stdlib free functions ----
    TasksWithTimeout = 80,
    TasksWithCancellation = 81,
    TasksParRace = 82,
    TasksSleep = 83,
    TasksYieldNow = 84,
    SyncWithLocks2 = 85,
    SyncWithLocks3 = 86,
    SyncWithLocks4 = 87,
    SyncWithLocks5 = 88,
    SyncWithLocks6 = 89,
    SyncWithLocks7 = 90,
    SyncWithLocks8 = 91,
    SyncWithLocks9 = 92,
    SyncWithLocks10 = 93,
    StreamsMerge = 94,
    StreamsChain = 95,
    StreamsZip = 96,
    JsonEncode = 97,
    JsonDecode = 98,
    JsonDecodeInt = 99,
    JsonQuote = 100,
    // Slots 101..=102 reserved (retired legacy `Tiny` codec).

    // ---- Well-known methods with special compiler semantics ----
    DropMethod = 120,
    CursorNextMethod = 121,
    IterableCursorMethod = 122,
    ScopeSpawnMethod = 123,
    ScopeServeMethod = 124,
    ServiceCallMethod = 125,
    ArrayParMapMethod = 126,
    ArrayParEachMethod = 127,
    ArrayForEachMethod = 128,
    ArrayMapMethod = 129,
    ArrayFilterMethod = 130,
    ArrayAppendingMethod = 131,
    ArrayContainsMethod = 132,
    ArrayContainsWhereMethod = 133,
    ResultMapMethod = 134,
    ResultMapErrorMethod = 135,
    ResultAndThenMethod = 136,
    ResultUnwrapOrMethod = 137,
    OptionalMapMethod = 138,
    OptionalAndThenMethod = 139,
    OptionalUnwrapOrMethod = 140,
    MutexReadMethod = 141,
    MutexUpdateMethod = 142,
    MutexWithLockMethod = 143,
    SemaphoreAcquireMethod = 145,
    SemaphoreTryAcquireMethod = 146,
    SemaphoreReleaseMethod = 147,
    SemaphoreWithPermitMethod = 148,
    SemaphoreTryWithPermitMethod = 149,
    AtomicReadMethod = 150,
    AtomicAddMethod = 151,
    AtomicFetchAddMethod = 152,
    ChannelSendMethod = 153,
    ChannelRecvMethod = 154,
    SocketReadMethod = 155,
    SocketReadByteMethod = 156,
    SocketReadLineMethod = 157,
    SocketWriteAllMethod = 158,
    SocketCloseMethod = 159,
    FileOpenMethod = 160,
    FileOpenReadOnlyMethod = 446,
    FileReadLineMethod = 161,
    FileReadAllMethod = 162,
    FileWriteAllMethod = 163,
    FileReaderMethod = 164,
    FileCloseMethod = 165,
    ReaderReadLineMethod = 166,
    StringNormalizedMethod = 167,
    StringPrefixMethod = 168,
    StringSliceUtf8Method = 169,
    DictRemovingMethod = 170,
    IntCheckedAddMethod = 171,
    IntCheckedSubMethod = 172,
    IntCheckedMulMethod = 173,
    IntSatAddMethod = 174,
    IntSatSubMethod = 175,
    IntSatMulMethod = 176,
    EncodeMethod = 177,
    DecodeMethod = 178,
    DebugDescriptionMethod = 179,
    DisplayDescriptionMethod = 180,
    EquatableEqualsMethod = 181,
    HashableHashMethod = 182,
    ComparableCompareMethod = 183,
    StreamBufferMethod = 184,
    StreamLatestMethod = 185,
    CancellationCancelMethod = 186,
    CancellationIsCancelledMethod = 187,
    EncoderBeginRecordMethod = 188,
    EncoderFieldMethod = 189,
    EncoderEndRecordMethod = 190,
    EncoderBeginEnumMethod = 191,
    EncoderEndEnumMethod = 192,

    // ---- Extended stdlib types, traits & methods (strictly >= 200 for ABI stability) ----
    MapAlias = 200,
    DefaultTrait = 201,
    DefaultValueMethod = 202,
    Listener = 203,
    Stream = 204,
    SetCtor = 205,
    SetFromMethod = 206,

    // ---- Codec trait methods (`guide/src/stdlib/codecs.md#encode-and-decode`, `guide/src/stdlib/codecs.md#decoder-and-recorddecoder`) ----
    EncoderIntegerMethod = 210,
    EncoderStringMethod = 211,
    EncoderBooleanMethod = 212,
    EncoderNullMethod = 213,
    DecoderRecordMethod = 214,
    DecoderIntegerMethod = 215,
    DecoderStringMethod = 216,
    DecoderBooleanMethod = 217,
    DecoderOptionalMethod = 218,
    RecordDecoderFieldMethod = 219,
    RecordDecoderRequiredMethod = 220,
    HasherCombineMethod = 221,
    HasherFinishMethod = 222,

    // ---- String & view methods ----
    StringSuffixMethod = 225,
    StringDropFirstMethod = 226,
    StringDropLastMethod = 227,
    StringHasPrefixMethod = 228,
    StringHasSuffixMethod = 229,
    StringContainsMethod = 230,
    StringByteOffsetOfMethod = 231,
    StringTrimmedMethod = 232,
    StringLowercasedMethod = 233,
    StringUppercasedMethod = 234,
    StringReplacingMethod = 235,
    StringSplitSeparatorMethod = 236,
    StringLinesMethod = 237,
    StringRepeatingMethod = 238,
    Utf8ViewToArrayMethod = 239,
    ScalarViewToArrayMethod = 240,

    // ---- Array<T> methods ----
    ArrayGetMethod = 245,
    ArraySliceMethod = 246,
    ArrayAppendingContentsOfMethod = 247,
    ArrayInsertingAtMethod = 248,
    ArrayRemovingAtMethod = 249,
    ArrayRemovingFirstMethod = 250,
    ArrayRemovingLastMethod = 251,
    ArrayReplacingAtWithMethod = 252,
    ArrayReversedMethod = 253,
    ArraySortedMethod = 254,
    ArraySortedByMethod = 255,
    ArrayCompactMapMethod = 256,
    ArrayFlatMapMethod = 257,
    ArrayReduceMethod = 258,
    ArrayEnumeratedMethod = 259,
    ArrayFirstWhereMethod = 260,
    ArrayAllSatisfyMethod = 261,
    ArrayJoinMethod = 262,
    ArrayCursorInMethod = 264,
    ArrayBufferMethod = 265,
    ArrayLatestMethod = 266,

    // ---- Dictionary<K, V> / Map<K, V> methods ----
    DictContainsKeyMethod = 270,
    DictGetDefaultMethod = 271,
    DictInsertingForKeyMethod = 272,
    DictMergingMethod = 273,
    DictMapValuesMethod = 274,
    DictFilterMethod = 275,
    DictKeysMethod = 276,
    DictValuesMethod = 277,

    // ---- Set<T> methods ----
    SetContainsMethod = 285,
    SetInsertingMethod = 286,
    SetRemovingMethod = 287,
    SetUnionMethod = 288,
    SetIntersectionMethod = 289,
    SetSubtractingMethod = 290,
    SetSymmetricDifferenceMethod = 291,
    SetIsSubsetOfMethod = 292,
    SetIsSupersetOfMethod = 293,
    SetIsDisjointWithMethod = 294,
    SetToArrayMethod = 295,

    // ---- Numeric methods ----
    IntCheckedDivMethod = 305,
    IntAbsMethod = 306,
    IntMinMethod = 307,
    IntMaxMethod = 308,
    IntClampedToMethod = 309,

    // ---- Stream & I/O methods ----
    StreamMapMethod = 310,
    StreamFilterMethod = 311,
    StreamParMapMethod = 312,
    StreamParEachMethod = 313,
    StreamToArrayMethod = 314,
    StreamsMergeCollection = 317,
    SocketConnectMethod = 320,
    SocketConnectHostMethod = 440,
    SocketPeerEndpointMethod = 441,
    UdpSocket = 447,
    UdpBind = 448,
    UdpConnect = 449,
    UdpLocal = 450,
    UdpPeer = 451,
    UdpSend = 452,
    UdpSendTo = 453,
    UdpReceive = 454,
    UdpClose = 455,
    ListenerBindMethod = 321,
    ListenerAcceptMethod = 322,
    ListenerLocalPortMethod = 323,
    ListenerConnectionsMethod = 324,
    ListenerCloseMethod = 325,
    ReaderReadBytesMethod = 326,
    Float64ToBitsMethod = 327,
    Float64FromBitsMethod = 328,
    Float64IsNaNMethod = 329,
    Float64IsInfiniteMethod = 330,
    Float64IsFiniteMethod = 331,
    Float64IsSignNegativeMethod = 332,
    SocketWriteBytesMethod = 333,
    FileWriteBytesMethod = 334,
    StringFromUtf8Method = 335,
    StringFromUtf8LossyMethod = 336,

    // ---- TBB-inspired concurrency, pipeline, worklist & Result ergonomics (340..=375) ----
    ResultOkMethod = 340,
    ResultErrMethod = 341,
    ArrayStreamMethod = 342,
    SetStreamMethod = 343,
    RangeStreamMethod = 344,
    ClosedRangeStreamMethod = 345,
    StreamStreamMethod = 346,
    Pool = 347,
    PoolCtor = 348,
    PoolLimitMethod = 349,
    TasksWithPoolLimit = 350,
    TasksWithPoolHandle = 351,
    Feeder = 352,
    FeederPushMethod = 353,
    FeederPushAllMethod = 354,
    FeederCloseMethod = 355,
    StreamsWorklist = 356,
    StreamsWorklistDedup = 357,
    StreamParMapOrderedMethod = 358,
    ArrayParMapOrderedMethod = 359,
    ArrayParReduceMethod = 360,
    StreamParReduceMethod = 361,
    StreamBatchedMethod = 362,
    StreamTryMapMethod = 363,
    StreamTryParMapMethod = 364,
    StreamTryParMapOrderedMethod = 365,

    // Scope-free traversal and bounded manual iteration.
    Sequence = 366,
    SequenceIterMethod = 367,
    IterableWithCursorMethod = 368,
    RangeContainsMethod = 369,
    ClosedRangeContainsMethod = 370,
    RangeExactCountMethod = 371,
    ClosedRangeExactCountMethod = 372,
    StreamFromPull = 373,
    Utf16View = 380,
    Utf32View = 381,
    Utf16ViewToArrayMethod = 382,
    Utf32ViewToArrayMethod = 383,
    UnicodeScalarFromIntMethod = 384,
    UnicodeScalarValueMethod = 385,
    StringFromScalarsMethod = 386,
    ArrayFirstIndexOfMethod = 387,
    ArrayFirstIndexOfInMethod = 388,
    ArrayFirstIndexWhereMethod = 389,
    ArrayFirstIndexWhereInMethod = 390,
    ArrayLastIndexOfMethod = 391,
    ArrayLastIndexOfInMethod = 392,
    ArrayLastIndexWhereMethod = 393,
    ArrayLastIndexWhereInMethod = 394,
    Utf8ViewFirstIndexOfMethod = 395,
    Utf8ViewFirstIndexOfInMethod = 396,
    Utf8ViewFirstIndexWhereMethod = 397,
    Utf8ViewFirstIndexWhereInMethod = 398,
    Utf8ViewLastIndexOfMethod = 399,
    Utf8ViewLastIndexOfInMethod = 400,
    Utf8ViewLastIndexWhereMethod = 401,
    Utf8ViewLastIndexWhereInMethod = 402,
    ArrayLastWhereMethod = 403,
    ArrayPrefixMethod = 404,
    ArraySuffixMethod = 405,
    ArrayDropFirstMethod = 406,
    ArrayDropLastMethod = 407,
    ArrayHasPrefixMethod = 408,
    ArrayHasSuffixMethod = 409,
    ArraySplitOnceMethod = 410,
    ArraySplitLastMethod = 411,
    StringFirstWhereMethod = 412,
    StringLastWhereMethod = 413,
    StringFilterMethod = 414,
    StringMapMethod = 415,
    StringSortedMethod = 416,
    StringSortedByMethod = 417,
    StringByteOffsetOfInMethod = 418,
    StringLastByteOffsetOfMethod = 419,
    StringLastByteOffsetOfInMethod = 420,
    IntSatNegMethod = 480,
    IntSatAbsMethod = 481,
    IntSatDivMethod = 482,
    IntSatPowMethod = 483,
    TaskScopedBind = 484,
    TaskScopedRead = 485,
    SignalRegister = 486,
    // Slot 487 reserved (`json.decode` has one declaration with defaults).
    EncoderFloatMethod = 488,
    DecoderFloatMethod = 489,
    SemaphoreWithPermitWithinMethod = 490,
    SocketIsQuietMethod = 491,
    JsonErrorPlace = 492,
    StreamBatchedTimedMethod = 493,
    UdpSetBuffer = 494,
    UdpBuffer = 495,
    UdpDropped = 496,
    RangePosition = 497,
    RangeValue = 498,
    SocketResetMethod = 499,
    UdpReceiveMany = 500,
    FileReaderAtMethod = 502,
    FileSizeMethod = 503,
    SharedFile = 504,
    SharedFileOpen = 505,
    SharedFileReader = 506,
    SharedFileSize = 507,
    SocketFinishMethod = 508,
    ListenerLocalEndpoint = 510,
    SocketUnconfirmedBytesMethod = 511,
}

impl WellKnown {
    /// Whether the lowering of this built-in function reads its options by
    /// position, so that an omitted one has to be filled in.
    pub fn takes_all_arguments(self) -> bool {
        matches!(self, Self::JsonEncode | Self::JsonDecode)
    }

    pub const fn is_string_view(id: DefId) -> bool {
        matches!(
            Self::from_def_id(id),
            Some(Self::Utf8View | Self::Utf16View | Self::Utf32View | Self::ScalarView)
        )
    }

    /// First `DefId` value allocated to user declarations (above all well-known IDs).
    /// Module summaries on disk hold ids, so raise `META_FORMAT_VERSION` with it.
    pub const FIRST_USER_DEF: u32 = 1024;

    /// Returns the canonical [`DefId`] for this well-known declaration.
    pub const fn def_id(self) -> DefId {
        DefId(self as u32)
    }

    /// Returns `true` if this well-known trait supports compiler synthesis on
    /// concrete structs and enums (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
    pub const fn is_synthesizable_trait(self) -> bool {
        matches!(
            self,
            Self::Encode | Self::Decode | Self::Debug | Self::Equatable | Self::Hashable
        )
    }

    /// Returns `true` if this well-known operation is an audited bounded,
    /// non-suspending runtime primitive safe inside `onExit` and `Drop.drop`
    /// (`guide/src/stdlib/intro.md#exit-action-onexit-and-drop-safety-contracts`).
    pub const fn is_audited_exit_safe(self) -> bool {
        matches!(
            self,
            Self::SemaphoreReleaseMethod
                | Self::AtomicReadMethod
                | Self::AtomicAddMethod
                | Self::AtomicFetchAddMethod
                | Self::CancellationCancelMethod
                | Self::CancellationIsCancelledMethod
                | Self::Assert
                | Self::Precondition
                | Self::IntCheckedAddMethod
                | Self::IntCheckedSubMethod
                | Self::IntCheckedMulMethod
                | Self::IntSatAddMethod
                | Self::IntSatSubMethod
                | Self::IntSatMulMethod
                | Self::IntSatNegMethod
                | Self::IntSatAbsMethod
                | Self::IntSatPowMethod
                | Self::IntSatDivMethod
                | Self::IntCheckedDivMethod
                | Self::IntAbsMethod
                | Self::IntMinMethod
                | Self::IntMaxMethod
                | Self::IntClampedToMethod
                | Self::SocketCloseMethod
                | Self::SocketResetMethod
                | Self::SocketIsQuietMethod
                | Self::SocketUnconfirmedBytesMethod
                | Self::UdpClose
                | Self::FileCloseMethod
                | Self::ListenerLocalPortMethod
                | Self::ListenerCloseMethod
                | Self::Float64ToBitsMethod
                | Self::Float64FromBitsMethod
                | Self::Float64IsNaNMethod
                | Self::Float64IsInfiniteMethod
                | Self::Float64IsFiniteMethod
                | Self::Float64IsSignNegativeMethod
                | Self::ArrayStreamMethod
                | Self::SetStreamMethod
                | Self::RangeContainsMethod
                | Self::ClosedRangeContainsMethod
                | Self::RangeExactCountMethod
                | Self::ClosedRangeExactCountMethod
                | Self::StreamFromPull
                | Self::RangeStreamMethod
                | Self::ClosedRangeStreamMethod
                | Self::StreamStreamMethod
                | Self::PoolLimitMethod
                | Self::FeederCloseMethod
        )
    }

    /// Returns `true` if this well-known operation may park/suspend on I/O,
    /// locks, timers, or channels.
    pub const fn can_park(self) -> bool {
        matches!(
            self,
            Self::Print
                | Self::TasksSleep
                | Self::TasksYieldNow
                | Self::TasksWithTimeout
                | Self::TasksParRace
                | Self::IterableWithCursorMethod
                | Self::MutexReadMethod
                | Self::MutexUpdateMethod
                | Self::MutexWithLockMethod
                | Self::SyncWithLocks2
                | Self::SyncWithLocks3
                | Self::SyncWithLocks4
                | Self::SyncWithLocks5
                | Self::SyncWithLocks6
                | Self::SyncWithLocks7
                | Self::SyncWithLocks8
                | Self::SyncWithLocks9
                | Self::SyncWithLocks10
                | Self::SemaphoreAcquireMethod
                | Self::SemaphoreWithPermitMethod
                | Self::SemaphoreWithPermitWithinMethod
                | Self::ServiceCallMethod
                | Self::ScopeServeMethod
                | Self::ChannelSendMethod
                | Self::ChannelRecvMethod
                | Self::SocketReadMethod
                | Self::SocketReadByteMethod
                | Self::SocketReadLineMethod
                | Self::SocketWriteAllMethod
                | Self::SocketWriteBytesMethod
                | Self::SocketFinishMethod
                | Self::FileOpenMethod
                | Self::FileOpenReadOnlyMethod
                | Self::FileReadLineMethod
                | Self::FileReadAllMethod
                | Self::FileWriteAllMethod
                | Self::FileWriteBytesMethod
                | Self::FileReaderAtMethod
                | Self::FileSizeMethod
                | Self::SharedFileOpen
                | Self::SharedFileReader
                | Self::SharedFileSize
                | Self::ReaderReadLineMethod
                | Self::ReaderReadBytesMethod
                | Self::UdpBind
                | Self::UdpConnect
                | Self::UdpLocal
                | Self::UdpPeer
                | Self::UdpSend
                | Self::UdpSendTo
                | Self::UdpReceive
                | Self::UdpReceiveMany
                | Self::UdpSetBuffer
                | Self::UdpBuffer
                | Self::UdpDropped
                | Self::SocketConnectMethod
                | Self::SocketConnectHostMethod
                | Self::SocketPeerEndpointMethod
                | Self::ListenerBindMethod
                | Self::ListenerAcceptMethod
                | Self::StreamBatchedMethod
                | Self::StreamBatchedTimedMethod
        )
    }

    /// Returns `true` if this well-known operation spawns child tasks.
    pub const fn can_spawn(self) -> bool {
        matches!(
            self,
            Self::WithScope
                | Self::IterableWithCursorMethod
                | Self::ScopeSpawnMethod
                | Self::ScopeServeMethod
                | Self::ArrayParMapMethod
                | Self::ArrayParEachMethod
                | Self::TasksParRace
                | Self::TasksWithTimeout
                | Self::StreamsMerge
                | Self::StreamsMergeCollection
                | Self::StreamBufferMethod
                | Self::StreamLatestMethod
                | Self::StreamParMapMethod
                | Self::StreamParEachMethod
                | Self::ArrayBufferMethod
                | Self::ArrayLatestMethod
                | Self::TasksWithPoolLimit
                | Self::TasksWithPoolHandle
                | Self::StreamsWorklist
                | Self::StreamsWorklistDedup
                | Self::StreamParMapOrderedMethod
                | Self::ArrayParMapOrderedMethod
                | Self::ArrayParReduceMethod
                | Self::StreamParReduceMethod
                | Self::StreamTryParMapMethod
                | Self::StreamTryParMapOrderedMethod
                | Self::StreamBatchedTimedMethod
        )
    }
}

/// Canonical ordered-label callable identity `(BaseName, Vec<Option<String>>)`
/// (`guide/src/functions-and-closures.md#labels-are-part-of-the-name-no-type-overloading`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CallableKey {
    /// Base function or method name (e.g. `find`, `scoped`, `print`).
    pub base_name: String,
    /// Ordered external argument labels (`None` denotes `_` unlabeled).
    pub labels: Vec<Option<String>>,
}

impl CallableKey {
    /// Constructs a new [`CallableKey`].
    pub fn new(base_name: impl Into<String>, labels: Vec<Option<String>>) -> Self {
        Self {
            base_name: base_name.into(),
            labels,
        }
    }

    /// Constructs a zero-argument callable key `name()`.
    pub fn zero_arg(base_name: impl Into<String>) -> Self {
        Self {
            base_name: base_name.into(),
            labels: Vec::new(),
        }
    }

    /// Formats the key in Finch selector notation, e.g. `scoped(_:onExit:)`,
    /// `find(byID:)`, or `points()`.
    pub fn selector_string(&self) -> String {
        if self.labels.is_empty() {
            return format!("{}()", self.base_name);
        }
        let mut s = format!("{}(", self.base_name);
        for lbl in &self.labels {
            match lbl {
                Some(name) => {
                    s.push_str(name);
                    s.push(':');
                }
                None => s.push_str("_:"),
            }
        }
        s.push(')');
        s
    }
}

impl fmt::Display for CallableKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.selector_string())
    }
}

/// Monotonic allocator for user [`DefId`]s.
#[derive(Debug, Clone)]
pub struct DefIdGen {
    next: u32,
}

impl Default for DefIdGen {
    fn default() -> Self {
        Self {
            next: WellKnown::FIRST_USER_DEF,
        }
    }
}

impl DefIdGen {
    /// Creates a new generator starting at [`WellKnown::FIRST_USER_DEF`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates and returns the next unique [`DefId`].
    pub fn next_id(&mut self) -> DefId {
        let id = DefId(self.next);
        self.next = self.next.saturating_add(1);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_ids_round_trip_and_leave_reserved_slots_unused() {
        for &item in WellKnown::ALL {
            let id = item.def_id();
            assert!(id.raw() < WellKnown::FIRST_USER_DEF, "{item:?}");
            assert_eq!(WellKnown::from_def_id(id), Some(item));
        }
        // 101 and 102 previously identified the retired Tiny codec.
        for raw in [0, 101, 102, 487, WellKnown::FIRST_USER_DEF, u32::MAX] {
            assert_eq!(WellKnown::from_def_id(DefId(raw)), None, "{raw}");
        }
    }

    #[test]
    fn def_id_gen_saturates_without_panicking() {
        let mut id_gen = DefIdGen { next: u32::MAX - 1 };
        assert_eq!(id_gen.next_id(), DefId(u32::MAX - 1));
        assert_eq!(id_gen.next_id(), DefId(u32::MAX));
        assert_eq!(id_gen.next_id(), DefId(u32::MAX));
    }
}
