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
    /// First module ID allocated to user/imported modules.
    pub const FIRST_USER: u32 = 64;
}

/// Well-known standard library and prelude declarations recognized strictly by
/// canonical [`DefId`] identity (`guide/src/stdlib/prelude.md`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`, `guide/src/traits-and-generics.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum WellKnown {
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
    MutexUnlockMethod = 144,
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
    ArrayCursorZeroArgMethod = 263,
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
}

impl WellKnown {
    /// First `DefId` value allocated to user declarations (above all well-known IDs).
    pub const FIRST_USER_DEF: u32 = 512;

    /// Returns the canonical [`DefId`] for this well-known declaration.
    pub const fn def_id(self) -> DefId {
        DefId(self as u32)
    }

    /// Converts a [`DefId`] back into its [`WellKnown`] variant, if any.
    pub const fn from_def_id(id: DefId) -> Option<Self> {
        match id.0 {
            1 => Some(Self::Print),
            2 => Some(Self::Assert),
            3 => Some(Self::Precondition),
            4 => Some(Self::Scoped),
            5 => Some(Self::ScopedAcquire),
            6 => Some(Self::WithScope),
            10 => Some(Self::Send),
            11 => Some(Self::Drop),
            12 => Some(Self::Cursor),
            13 => Some(Self::Iterable),
            14 => Some(Self::Encode),
            15 => Some(Self::Encoder),
            16 => Some(Self::Decode),
            17 => Some(Self::Decoder),
            18 => Some(Self::RecordDecoder),
            19 => Some(Self::Debug),
            20 => Some(Self::Display),
            21 => Some(Self::Equatable),
            22 => Some(Self::Hashable),
            23 => Some(Self::Comparable),
            30 => Some(Self::Optional),
            31 => Some(Self::Result),
            32 => Some(Self::Never),
            33 => Some(Self::Field),
            34 => Some(Self::Range),
            35 => Some(Self::ClosedRange),
            36 => Some(Self::Utf8View),
            37 => Some(Self::ScalarView),
            38 => Some(Self::UnicodeScalar),
            39 => Some(Self::NormalizationForm),
            40 => Some(Self::EncodeError),
            41 => Some(Self::DecodeError),
            42 => Some(Self::Ordering),
            43 => Some(Self::Hasher),
            50 => Some(Self::Atomic),
            51 => Some(Self::Mutex),
            52 => Some(Self::Semaphore),
            53 => Some(Self::Service),
            54 => Some(Self::ServiceError),
            55 => Some(Self::StartupError),
            56 => Some(Self::Scope),
            57 => Some(Self::Channel),
            58 => Some(Self::SendError),
            59 => Some(Self::Cancellation),
            60 => Some(Self::TimeoutError),
            61 => Some(Self::CancellationError),
            62 => Some(Self::Socket),
            63 => Some(Self::File),
            64 => Some(Self::Reader),
            65 => Some(Self::IOError),
            66 => Some(Self::JsonError),
            67 => Some(Self::PermitAttempt),
            80 => Some(Self::TasksWithTimeout),
            81 => Some(Self::TasksWithCancellation),
            82 => Some(Self::TasksParRace),
            83 => Some(Self::TasksSleep),
            84 => Some(Self::TasksYieldNow),
            85 => Some(Self::SyncWithLocks2),
            86 => Some(Self::SyncWithLocks3),
            87 => Some(Self::SyncWithLocks4),
            88 => Some(Self::SyncWithLocks5),
            89 => Some(Self::SyncWithLocks6),
            90 => Some(Self::SyncWithLocks7),
            91 => Some(Self::SyncWithLocks8),
            92 => Some(Self::SyncWithLocks9),
            93 => Some(Self::SyncWithLocks10),
            94 => Some(Self::StreamsMerge),
            95 => Some(Self::StreamsChain),
            96 => Some(Self::StreamsZip),
            97 => Some(Self::JsonEncode),
            98 => Some(Self::JsonDecode),
            99 => Some(Self::JsonDecodeInt),
            100 => Some(Self::JsonQuote),
            120 => Some(Self::DropMethod),
            121 => Some(Self::CursorNextMethod),
            122 => Some(Self::IterableCursorMethod),
            123 => Some(Self::ScopeSpawnMethod),
            124 => Some(Self::ScopeServeMethod),
            125 => Some(Self::ServiceCallMethod),
            126 => Some(Self::ArrayParMapMethod),
            127 => Some(Self::ArrayParEachMethod),
            128 => Some(Self::ArrayForEachMethod),
            129 => Some(Self::ArrayMapMethod),
            130 => Some(Self::ArrayFilterMethod),
            131 => Some(Self::ArrayAppendingMethod),
            132 => Some(Self::ArrayContainsMethod),
            133 => Some(Self::ArrayContainsWhereMethod),
            134 => Some(Self::ResultMapMethod),
            135 => Some(Self::ResultMapErrorMethod),
            136 => Some(Self::ResultAndThenMethod),
            137 => Some(Self::ResultUnwrapOrMethod),
            138 => Some(Self::OptionalMapMethod),
            139 => Some(Self::OptionalAndThenMethod),
            140 => Some(Self::OptionalUnwrapOrMethod),
            141 => Some(Self::MutexReadMethod),
            142 => Some(Self::MutexUpdateMethod),
            143 => Some(Self::MutexWithLockMethod),
            144 => Some(Self::MutexUnlockMethod),
            145 => Some(Self::SemaphoreAcquireMethod),
            146 => Some(Self::SemaphoreTryAcquireMethod),
            147 => Some(Self::SemaphoreReleaseMethod),
            148 => Some(Self::SemaphoreWithPermitMethod),
            149 => Some(Self::SemaphoreTryWithPermitMethod),
            150 => Some(Self::AtomicReadMethod),
            151 => Some(Self::AtomicAddMethod),
            152 => Some(Self::AtomicFetchAddMethod),
            153 => Some(Self::ChannelSendMethod),
            154 => Some(Self::ChannelRecvMethod),
            155 => Some(Self::SocketReadMethod),
            156 => Some(Self::SocketReadByteMethod),
            157 => Some(Self::SocketReadLineMethod),
            158 => Some(Self::SocketWriteAllMethod),
            159 => Some(Self::SocketCloseMethod),
            160 => Some(Self::FileOpenMethod),
            161 => Some(Self::FileReadLineMethod),
            162 => Some(Self::FileReadAllMethod),
            163 => Some(Self::FileWriteAllMethod),
            164 => Some(Self::FileReaderMethod),
            165 => Some(Self::FileCloseMethod),
            166 => Some(Self::ReaderReadLineMethod),
            167 => Some(Self::StringNormalizedMethod),
            168 => Some(Self::StringPrefixMethod),
            169 => Some(Self::StringSliceUtf8Method),
            170 => Some(Self::DictRemovingMethod),
            171 => Some(Self::IntCheckedAddMethod),
            172 => Some(Self::IntCheckedSubMethod),
            173 => Some(Self::IntCheckedMulMethod),
            174 => Some(Self::IntSatAddMethod),
            175 => Some(Self::IntSatSubMethod),
            176 => Some(Self::IntSatMulMethod),
            177 => Some(Self::EncodeMethod),
            178 => Some(Self::DecodeMethod),
            179 => Some(Self::DebugDescriptionMethod),
            180 => Some(Self::DisplayDescriptionMethod),
            181 => Some(Self::EquatableEqualsMethod),
            182 => Some(Self::HashableHashMethod),
            183 => Some(Self::ComparableCompareMethod),
            184 => Some(Self::StreamBufferMethod),
            185 => Some(Self::StreamLatestMethod),
            186 => Some(Self::CancellationCancelMethod),
            187 => Some(Self::CancellationIsCancelledMethod),
            188 => Some(Self::EncoderBeginRecordMethod),
            189 => Some(Self::EncoderFieldMethod),
            190 => Some(Self::EncoderEndRecordMethod),
            191 => Some(Self::EncoderBeginEnumMethod),
            192 => Some(Self::EncoderEndEnumMethod),
            200 => Some(Self::MapAlias),
            201 => Some(Self::DefaultTrait),
            202 => Some(Self::DefaultValueMethod),
            203 => Some(Self::Listener),
            204 => Some(Self::Stream),
            205 => Some(Self::SetCtor),
            206 => Some(Self::SetFromMethod),
            210 => Some(Self::EncoderIntegerMethod),
            211 => Some(Self::EncoderStringMethod),
            212 => Some(Self::EncoderBooleanMethod),
            213 => Some(Self::EncoderNullMethod),
            214 => Some(Self::DecoderRecordMethod),
            215 => Some(Self::DecoderIntegerMethod),
            216 => Some(Self::DecoderStringMethod),
            217 => Some(Self::DecoderBooleanMethod),
            218 => Some(Self::DecoderOptionalMethod),
            219 => Some(Self::RecordDecoderFieldMethod),
            220 => Some(Self::RecordDecoderRequiredMethod),
            221 => Some(Self::HasherCombineMethod),
            222 => Some(Self::HasherFinishMethod),
            225 => Some(Self::StringSuffixMethod),
            226 => Some(Self::StringDropFirstMethod),
            227 => Some(Self::StringDropLastMethod),
            228 => Some(Self::StringHasPrefixMethod),
            229 => Some(Self::StringHasSuffixMethod),
            230 => Some(Self::StringContainsMethod),
            231 => Some(Self::StringByteOffsetOfMethod),
            232 => Some(Self::StringTrimmedMethod),
            233 => Some(Self::StringLowercasedMethod),
            234 => Some(Self::StringUppercasedMethod),
            235 => Some(Self::StringReplacingMethod),
            236 => Some(Self::StringSplitSeparatorMethod),
            237 => Some(Self::StringLinesMethod),
            238 => Some(Self::StringRepeatingMethod),
            239 => Some(Self::Utf8ViewToArrayMethod),
            240 => Some(Self::ScalarViewToArrayMethod),
            245 => Some(Self::ArrayGetMethod),
            246 => Some(Self::ArraySliceMethod),
            247 => Some(Self::ArrayAppendingContentsOfMethod),
            248 => Some(Self::ArrayInsertingAtMethod),
            249 => Some(Self::ArrayRemovingAtMethod),
            250 => Some(Self::ArrayRemovingFirstMethod),
            251 => Some(Self::ArrayRemovingLastMethod),
            252 => Some(Self::ArrayReplacingAtWithMethod),
            253 => Some(Self::ArrayReversedMethod),
            254 => Some(Self::ArraySortedMethod),
            255 => Some(Self::ArraySortedByMethod),
            256 => Some(Self::ArrayCompactMapMethod),
            257 => Some(Self::ArrayFlatMapMethod),
            258 => Some(Self::ArrayReduceMethod),
            259 => Some(Self::ArrayEnumeratedMethod),
            260 => Some(Self::ArrayFirstWhereMethod),
            261 => Some(Self::ArrayAllSatisfyMethod),
            262 => Some(Self::ArrayJoinMethod),
            263 => Some(Self::ArrayCursorZeroArgMethod),
            264 => Some(Self::ArrayCursorInMethod),
            265 => Some(Self::ArrayBufferMethod),
            266 => Some(Self::ArrayLatestMethod),
            270 => Some(Self::DictContainsKeyMethod),
            271 => Some(Self::DictGetDefaultMethod),
            272 => Some(Self::DictInsertingForKeyMethod),
            273 => Some(Self::DictMergingMethod),
            274 => Some(Self::DictMapValuesMethod),
            275 => Some(Self::DictFilterMethod),
            276 => Some(Self::DictKeysMethod),
            277 => Some(Self::DictValuesMethod),
            285 => Some(Self::SetContainsMethod),
            286 => Some(Self::SetInsertingMethod),
            287 => Some(Self::SetRemovingMethod),
            288 => Some(Self::SetUnionMethod),
            289 => Some(Self::SetIntersectionMethod),
            290 => Some(Self::SetSubtractingMethod),
            291 => Some(Self::SetSymmetricDifferenceMethod),
            292 => Some(Self::SetIsSubsetOfMethod),
            293 => Some(Self::SetIsSupersetOfMethod),
            294 => Some(Self::SetIsDisjointWithMethod),
            295 => Some(Self::SetToArrayMethod),
            305 => Some(Self::IntCheckedDivMethod),
            306 => Some(Self::IntAbsMethod),
            307 => Some(Self::IntMinMethod),
            308 => Some(Self::IntMaxMethod),
            309 => Some(Self::IntClampedToMethod),
            310 => Some(Self::StreamMapMethod),
            311 => Some(Self::StreamFilterMethod),
            312 => Some(Self::StreamParMapMethod),
            313 => Some(Self::StreamParEachMethod),
            314 => Some(Self::StreamToArrayMethod),
            317 => Some(Self::StreamsMergeCollection),
            320 => Some(Self::SocketConnectMethod),
            321 => Some(Self::ListenerBindMethod),
            322 => Some(Self::ListenerAcceptMethod),
            323 => Some(Self::ListenerLocalPortMethod),
            324 => Some(Self::ListenerConnectionsMethod),
            325 => Some(Self::ListenerCloseMethod),
            326 => Some(Self::ReaderReadBytesMethod),
            327 => Some(Self::Float64ToBitsMethod),
            328 => Some(Self::Float64FromBitsMethod),
            329 => Some(Self::Float64IsNaNMethod),
            330 => Some(Self::Float64IsInfiniteMethod),
            331 => Some(Self::Float64IsFiniteMethod),
            332 => Some(Self::Float64IsSignNegativeMethod),
            333 => Some(Self::SocketWriteBytesMethod),
            334 => Some(Self::FileWriteBytesMethod),
            335 => Some(Self::StringFromUtf8Method),
            336 => Some(Self::StringFromUtf8LossyMethod),
            340 => Some(Self::ResultOkMethod),
            341 => Some(Self::ResultErrMethod),
            342 => Some(Self::ArrayStreamMethod),
            343 => Some(Self::SetStreamMethod),
            344 => Some(Self::RangeStreamMethod),
            345 => Some(Self::ClosedRangeStreamMethod),
            346 => Some(Self::StreamStreamMethod),
            347 => Some(Self::Pool),
            348 => Some(Self::PoolCtor),
            349 => Some(Self::PoolLimitMethod),
            350 => Some(Self::TasksWithPoolLimit),
            351 => Some(Self::TasksWithPoolHandle),
            352 => Some(Self::Feeder),
            353 => Some(Self::FeederPushMethod),
            354 => Some(Self::FeederPushAllMethod),
            355 => Some(Self::FeederCloseMethod),
            356 => Some(Self::StreamsWorklist),
            357 => Some(Self::StreamsWorklistDedup),
            358 => Some(Self::StreamParMapOrderedMethod),
            359 => Some(Self::ArrayParMapOrderedMethod),
            360 => Some(Self::ArrayParReduceMethod),
            361 => Some(Self::StreamParReduceMethod),
            362 => Some(Self::StreamBatchedMethod),
            363 => Some(Self::StreamTryMapMethod),
            364 => Some(Self::StreamTryParMapMethod),
            365 => Some(Self::StreamTryParMapOrderedMethod),
            _ => None,
        }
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
            Self::MutexUnlockMethod
                | Self::SemaphoreReleaseMethod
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
                | Self::IntCheckedDivMethod
                | Self::IntAbsMethod
                | Self::IntMinMethod
                | Self::IntMaxMethod
                | Self::IntClampedToMethod
                | Self::SocketCloseMethod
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
                | Self::ServiceCallMethod
                | Self::ScopeServeMethod
                | Self::ChannelSendMethod
                | Self::ChannelRecvMethod
                | Self::SocketReadMethod
                | Self::SocketReadByteMethod
                | Self::SocketReadLineMethod
                | Self::SocketWriteAllMethod
                | Self::SocketWriteBytesMethod
                | Self::FileOpenMethod
                | Self::FileReadLineMethod
                | Self::FileReadAllMethod
                | Self::FileWriteAllMethod
                | Self::FileWriteBytesMethod
                | Self::ReaderReadLineMethod
                | Self::ReaderReadBytesMethod
                | Self::SocketConnectMethod
                | Self::ListenerBindMethod
                | Self::ListenerAcceptMethod
                | Self::StreamBatchedMethod
        )
    }

    /// Returns `true` if this well-known operation spawns child tasks.
    pub const fn can_spawn(self) -> bool {
        matches!(
            self,
            Self::WithScope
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
    fn def_id_gen_saturates_without_panicking() {
        let mut id_gen = DefIdGen { next: u32::MAX - 1 };
        assert_eq!(id_gen.next_id(), DefId(u32::MAX - 1));
        assert_eq!(id_gen.next_id(), DefId(u32::MAX));
        assert_eq!(id_gen.next_id(), DefId(u32::MAX));
    }
}
