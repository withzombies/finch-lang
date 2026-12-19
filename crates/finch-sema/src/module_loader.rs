//! Directory-as-module loading, single-file compilation support, external/Rust
//! binding summaries, and acyclic import graph verification (`guide/src/functions-and-closures.md`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_syntax::ast::{DeclKind, SourceFile};
use finch_syntax::{TargetEnv, parse_with_target};
use serde::{Deserialize, Serialize};

use crate::hir::{ExitEffectSummary, ParamSummary, TypeFacts};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId};
use crate::ty::Ty;

/// Hint for an unselected public Rust item so `finch-sema` can diagnose it
/// before linking (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalUnselectedHint {
    pub finch_name: String,
    pub owner_type: Option<String>,
    pub rust_path: String,
    pub suggestion: String,
}

/// Summary of a type exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTypeSummary {
    pub name: String,
    pub is_class: bool,
    pub is_opaque: bool,
    pub generic_params: Vec<String>,
    pub facts: TypeFacts,
    /// Optional source `DefId` used inside `ExternalFuncSummary` signatures so
    /// `finch-sema::seed_external_module` remaps `Ty::Opaque` / nominal `DefId`s
    /// cleanly to the newly allocated module `DefId`.
    #[serde(default)]
    pub source_def_id: Option<DefId>,
}

/// Parameter of an external function or method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalParamSummary {
    pub external_label: Option<String>,
    pub internal_name: String,
    pub ty: Ty,
    #[serde(default)]
    pub is_sending: bool,
    #[serde(default)]
    pub has_default: bool,
}

/// Function or method exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFuncSummary {
    pub name: String,
    pub owner_type: Option<String>,
    pub is_static: bool,
    pub params: Vec<ExternalParamSummary>,
    pub ret_ty: Ty,
    #[serde(default)]
    pub ret_sending: bool,
    #[serde(default)]
    pub c_symbol: Option<String>,
    #[serde(default)]
    pub is_blocking: bool,
    #[serde(default)]
    pub is_audited_exit_safe: bool,
    #[serde(default)]
    pub callback_summaries: Vec<ParamSummary>,
    /// Cross-module aliasing, retention and task-transfer effects. Absent
    /// for foreign declarations with no Finch body.
    #[serde(default)]
    pub ownership_summary: Option<crate::OwnershipSummary>,
    #[serde(default)]
    pub exit_summary: Option<ExitEffectSummary>,
}

impl ExternalFuncSummary {
    /// Returns the canonical ordered-label [`CallableKey`] for this function.
    pub fn callable_key(&self) -> CallableKey {
        CallableKey::new(
            self.name.clone(),
            self.params
                .iter()
                .map(|p| p.external_label.clone())
                .collect(),
        )
    }
}

/// Trait exported by an external module summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTraitSummary {
    pub name: String,
    pub assoc_types: Vec<String>,
    pub methods: Vec<ExternalFuncSummary>,
}

/// Summary of an externally compiled Finch module or Rust FFI crate importable
/// via `import <module_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalModuleSummary {
    pub package_name: String,
    pub module_name: String,
    pub is_rust_binding: bool,
    pub types: Vec<ExternalTypeSummary>,
    pub traits: Vec<ExternalTraitSummary>,
    pub functions: Vec<ExternalFuncSummary>,
    pub unselected_hints: Vec<ExternalUnselectedHint>,
}

/// Input specification for one Finch module (one directory of `.finch` files).
#[derive(Debug, Clone)]
pub struct ModuleInput {
    /// Dot-separated module name (e.g. `"main"`, `"scores"`, `"geometry"`, `"a.b"`).
    pub name: String,
    /// Optional explicit package name (defaults to the root package).
    pub package_name: Option<String>,
    /// `(virtual_or_real_file_name, source_text)` pairs sharing one module scope.
    pub files: Vec<(String, String)>,
}

/// Complete compilation input for a Finch package.
#[derive(Debug, Clone)]
pub struct PackageInput {
    pub package_name: String,
    pub root_module_name: String,
    pub modules: Vec<ModuleInput>,
    pub external_modules: Vec<ExternalModuleSummary>,
}

impl PackageInput {
    /// Builds a single-file root package input.
    pub fn single_file(file_name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            package_name: "main".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(file_name.into(), source.into())],
            }],
            external_modules: Vec::new(),
        }
    }
}

/// Only a test graph checks inline tests in the selected package. Upstream
/// packages and embedded standard modules always use their production graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportGraph {
    Production,
    Tests,
}

/// Parsed module before semantic collection.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    /// Set only for embedded toolchain files or a standalone module whose
    /// sources belong to one directory in the toolchain manifest.
    pub trusted_toolchain: Vec<ModuleId>,
    pub id: ModuleId,
    pub package_id: PackageId,
    pub package_name: String,
    pub name: String,
    pub files: Vec<SourceFile>,
    /// Direct import edges `(imported_module_name, import_span)`.
    pub raw_imports: Vec<(String, Span)>,
    /// Source locations for diagnostics, including in production builds.
    pub raw_test_imports: Vec<(String, Span)>,
    /// Resolved `ModuleId` imports (including stdlib and external modules).
    pub resolved_imports: Vec<ModuleId>,
    /// Test edges are never merged into the production import table.
    pub resolved_test_imports: Vec<ModuleId>,
}

/// All parsed modules and source map ready for semantic collection.
#[derive(Debug)]
pub struct LoadedPackage {
    pub package_id: PackageId,
    pub package_name: String,
    pub root_module: ModuleId,
    pub source_map: SourceMap,
    pub modules: BTreeMap<ModuleId, LoadedModule>,
    pub module_by_name: HashMap<String, ModuleId>,
    pub external_modules: HashMap<ModuleId, ExternalModuleSummary>,
    pub package_ids: HashMap<String, PackageId>,
    /// Topological checking order (dependencies before importers).
    pub topo_order: Vec<ModuleId>,
}

/// All well-known standard library modules in canonical `(import_name, ModuleId)` order.
pub const STDLIB_MODULES: &[(&str, ModuleId)] = &[
    ("tasks", ModuleId::STD_TASKS),
    ("sync", ModuleId::STD_SYNC),
    ("streams", ModuleId::STD_STREAMS),
    ("json", ModuleId::STD_JSON),
    ("path", ModuleId::STD_PATH),
    ("shlex", ModuleId::STD_SHLEX),
    ("io", ModuleId::STD_IO),
    ("time", ModuleId::STD_TIME),
    ("math", ModuleId::STD_MATH),
    ("strings", ModuleId::STD_STRINGS),
    ("collections", ModuleId::STD_COLLECTIONS),
    ("codec", ModuleId::STD_CODEC),
    ("toml", ModuleId::STD_TOML),
    ("asn1", ModuleId::STD_ASN1),
    ("encoding", ModuleId::STD_ENCODING),
    ("bytes", ModuleId::STD_BYTES),
    ("mem", ModuleId::STD_MEM),
    ("iter", ModuleId::STD_ITER),
    ("ranges", ModuleId::STD_RANGES),
    ("endian", ModuleId::STD_ENDIAN),
    ("random", ModuleId::STD_RANDOM),
    ("archive", ModuleId::STD_ARCHIVE),
    ("tar", ModuleId::STD_TAR),
    ("zip", ModuleId::STD_ZIP),
    ("uuid", ModuleId::STD_UUID),
    ("bignum", ModuleId::STD_BIGNUM),
    ("datetime", ModuleId::STD_DATETIME),
    ("log", ModuleId::STD_LOG),
    ("trace", ModuleId::STD_TRACE),
    ("fs", ModuleId::STD_FS),
    ("tempfile", ModuleId::STD_TEMPFILE),
    ("watch", ModuleId::STD_WATCH),
    ("hash", ModuleId::STD_HASH),
    ("crypto", ModuleId::STD_CRYPTO),
    ("compress", ModuleId::STD_COMPRESS),
    ("regex", ModuleId::STD_REGEX),
    ("sqlite", ModuleId::STD_SQLITE),
    ("http", ModuleId::STD_HTTP),
    ("redis", ModuleId::STD_REDIS),
    ("postgres", ModuleId::STD_POSTGRES),
    ("sql", ModuleId::STD_SQL),
    ("mysql", ModuleId::STD_MYSQL),
    ("tls", ModuleId::STD_TLS),
    ("process", ModuleId::STD_PROCESS),
    ("uri", ModuleId::STD_URI),
    ("cli", ModuleId::STD_CLI),
    ("fmt", ModuleId::STD_FMT),
    ("term", ModuleId::STD_TERM),
    ("bits", ModuleId::STD_BITS),
    ("ip", ModuleId::STD_IP),
    ("dns", ModuleId::STD_DNS),
];

/// Maps well-known standard library module names to reserved [`ModuleId`]s.
pub fn stdlib_module_id(name: &str) -> Option<ModuleId> {
    match name {
        "tasks" => Some(ModuleId::STD_TASKS),
        "sync" => Some(ModuleId::STD_SYNC),
        "streams" => Some(ModuleId::STD_STREAMS),
        "json" => Some(ModuleId::STD_JSON),
        "path" => Some(ModuleId::STD_PATH),
        "shlex" => Some(ModuleId::STD_SHLEX),
        "io" => Some(ModuleId::STD_IO),
        "time" => Some(ModuleId::STD_TIME),
        "math" => Some(ModuleId::STD_MATH),
        "strings" => Some(ModuleId::STD_STRINGS),
        "collections" => Some(ModuleId::STD_COLLECTIONS),
        "codec" => Some(ModuleId::STD_CODEC),
        "toml" => Some(ModuleId::STD_TOML),
        "asn1" => Some(ModuleId::STD_ASN1),
        "encoding" => Some(ModuleId::STD_ENCODING),
        "bytes" => Some(ModuleId::STD_BYTES),
        "mem" => Some(ModuleId::STD_MEM),
        "iter" => Some(ModuleId::STD_ITER),
        "ranges" => Some(ModuleId::STD_RANGES),
        "endian" => Some(ModuleId::STD_ENDIAN),
        "random" => Some(ModuleId::STD_RANDOM),
        "archive" => Some(ModuleId::STD_ARCHIVE),
        "tar" => Some(ModuleId::STD_TAR),
        "zip" => Some(ModuleId::STD_ZIP),
        "uuid" => Some(ModuleId::STD_UUID),
        "bignum" => Some(ModuleId::STD_BIGNUM),
        "datetime" => Some(ModuleId::STD_DATETIME),
        "log" => Some(ModuleId::STD_LOG),
        "trace" => Some(ModuleId::STD_TRACE),
        "fs" => Some(ModuleId::STD_FS),
        "tempfile" => Some(ModuleId::STD_TEMPFILE),
        "watch" => Some(ModuleId::STD_WATCH),
        "hash" => Some(ModuleId::STD_HASH),
        "crypto" => Some(ModuleId::STD_CRYPTO),
        "compress" => Some(ModuleId::STD_COMPRESS),
        "regex" => Some(ModuleId::STD_REGEX),
        "sqlite" => Some(ModuleId::STD_SQLITE),
        "http" => Some(ModuleId::STD_HTTP),
        "redis" => Some(ModuleId::STD_REDIS),
        "postgres" => Some(ModuleId::STD_POSTGRES),
        "sql" => Some(ModuleId::STD_SQL),
        "mysql" => Some(ModuleId::STD_MYSQL),
        "tls" => Some(ModuleId::STD_TLS),
        "process" => Some(ModuleId::STD_PROCESS),
        "uri" => Some(ModuleId::STD_URI),
        "cli" => Some(ModuleId::STD_CLI),
        "fmt" => Some(ModuleId::STD_FMT),
        "term" => Some(ModuleId::STD_TERM),
        "bits" => Some(ModuleId::STD_BITS),
        "ip" => Some(ModuleId::STD_IP),
        "dns" => Some(ModuleId::STD_DNS),
        _ => None,
    }
}

/// Embedded pure-Finch standard library `.finch` sources loaded on demand when a
/// package imports the corresponding standard module (`ModuleId::STD_*`).
pub fn embedded_stdlib_sources(
    mid: ModuleId,
) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
    const TASKS_FILES: &[(&str, &str)] = &[(
        "stdlib/tasks/tasks.finch",
        include_str!("../../../stdlib/tasks/tasks.finch"),
    )];
    const SYNC_FILES: &[(&str, &str)] = &[(
        "stdlib/sync/sync.finch",
        include_str!("../../../stdlib/sync/sync.finch"),
    )];
    const STREAMS_FILES: &[(&str, &str)] = &[(
        "stdlib/streams/streams.finch",
        include_str!("../../../stdlib/streams/streams.finch"),
    )];
    const PATH_FILES: &[(&str, &str)] = &[(
        "stdlib/path/path.finch",
        include_str!("../../../stdlib/path/path.finch"),
    )];
    const SHLEX_FILES: &[(&str, &str)] = &[(
        "stdlib/shlex/shlex.finch",
        include_str!("../../../stdlib/shlex/shlex.finch"),
    )];
    const IO_FILES: &[(&str, &str)] = &[
        (
            "stdlib/io/io.finch",
            include_str!("../../../stdlib/io/io.finch"),
        ),
        (
            "stdlib/io/path_and_addr.finch",
            include_str!("../../../stdlib/io/path_and_addr.finch"),
        ),
        (
            "stdlib/io/transport.finch",
            include_str!("../../../stdlib/io/transport.finch"),
        ),
        (
            "stdlib/io/network.finch",
            include_str!("../../../stdlib/io/network.finch"),
        ),
    ];
    const TIME_FILES: &[(&str, &str)] = &[(
        "stdlib/time/duration.finch",
        include_str!("../../../stdlib/time/duration.finch"),
    )];
    const MATH_FILES: &[(&str, &str)] = &[(
        "stdlib/core/math.finch",
        include_str!("../../../stdlib/core/math.finch"),
    )];
    const STRINGS_FILES: &[(&str, &str)] = &[(
        "stdlib/core/strings.finch",
        include_str!("../../../stdlib/core/strings.finch"),
    )];
    const COLLECTIONS_FILES: &[(&str, &str)] = &[
        (
            "stdlib/core/option_result.finch",
            include_str!("../../../stdlib/core/option_result.finch"),
        ),
        (
            "stdlib/core/collections.finch",
            include_str!("../../../stdlib/core/collections.finch"),
        ),
        (
            "stdlib/core/queues_and_bags.finch",
            include_str!("../../../stdlib/core/queues_and_bags.finch"),
        ),
        (
            "stdlib/core/traits.finch",
            include_str!("../../../stdlib/core/traits.finch"),
        ),
    ];
    const CODEC_FILES: &[(&str, &str)] = &[(
        "stdlib/codec/codecs.finch",
        include_str!("../../../stdlib/codec/codecs.finch"),
    )];
    const TOML_FILES: &[(&str, &str)] = &[(
        "stdlib/toml/toml.finch",
        include_str!("../../../stdlib/toml/toml.finch"),
    )];
    const ASN1_FILES: &[(&str, &str)] = &[(
        "stdlib/asn1/asn1.finch",
        include_str!("../../../stdlib/asn1/asn1.finch"),
    )];
    const ENCODING_FILES: &[(&str, &str)] = &[(
        "stdlib/encoding/encoding.finch",
        include_str!("../../../stdlib/encoding/encoding.finch"),
    )];
    const BYTES_FILES: &[(&str, &str)] = &[(
        "stdlib/bytes/bytes.finch",
        include_str!("../../../stdlib/bytes/bytes.finch"),
    )];
    const MEM_FILES: &[(&str, &str)] = &[(
        "stdlib/mem/mem.finch",
        include_str!("../../../stdlib/mem/mem.finch"),
    )];
    const ITER_FILES: &[(&str, &str)] = &[(
        "stdlib/iter/iter.finch",
        include_str!("../../../stdlib/iter/iter.finch"),
    )];
    const RANGES_FILES: &[(&str, &str)] = &[(
        "stdlib/ranges/ranges.finch",
        include_str!("../../../stdlib/ranges/ranges.finch"),
    )];
    const ARCHIVE_FILES: &[(&str, &str)] = &[(
        "stdlib/archive/archive.finch",
        include_str!("../../../stdlib/archive/archive.finch"),
    )];
    const TAR_FILES: &[(&str, &str)] = &[(
        "stdlib/tar/tar.finch",
        include_str!("../../../stdlib/tar/tar.finch"),
    )];
    const ZIP_FILES: &[(&str, &str)] = &[(
        "stdlib/zip/zip.finch",
        include_str!("../../../stdlib/zip/zip.finch"),
    )];
    const UUID_FILES: &[(&str, &str)] = &[(
        "stdlib/uuid/uuid.finch",
        include_str!("../../../stdlib/uuid/uuid.finch"),
    )];
    const RANDOM_FILES: &[(&str, &str)] = &[(
        "stdlib/random/random.finch",
        include_str!("../../../stdlib/random/random.finch"),
    )];
    const ENDIAN_FILES: &[(&str, &str)] = &[(
        "stdlib/endian/endian.finch",
        include_str!("../../../stdlib/endian/endian.finch"),
    )];
    const BIGNUM_FILES: &[(&str, &str)] = &[(
        "stdlib/bignum/bignum.finch",
        include_str!("../../../stdlib/bignum/bignum.finch"),
    )];
    const DATETIME_FILES: &[(&str, &str)] = &[(
        "stdlib/datetime/datetime.finch",
        include_str!("../../../stdlib/datetime/datetime.finch"),
    )];
    const LOG_FILES: &[(&str, &str)] = &[(
        "stdlib/log/log.finch",
        include_str!("../../../stdlib/log/log.finch"),
    )];
    const TRACE_FILES: &[(&str, &str)] = &[(
        "stdlib/trace/trace.finch",
        include_str!("../../../stdlib/trace/trace.finch"),
    )];
    const FS_FILES: &[(&str, &str)] = &[(
        "stdlib/fs/fs.finch",
        include_str!("../../../stdlib/fs/fs.finch"),
    )];
    const TEMPFILE_FILES: &[(&str, &str)] = &[(
        "stdlib/tempfile/tempfile.finch",
        include_str!("../../../stdlib/tempfile/tempfile.finch"),
    )];
    const WATCH_FILES: &[(&str, &str)] = &[(
        "stdlib/watch/watch.finch",
        include_str!("../../../stdlib/watch/watch.finch"),
    )];
    const HASH_FILES: &[(&str, &str)] = &[(
        "stdlib/hash/hash.finch",
        include_str!("../../../stdlib/hash/hash.finch"),
    )];
    const CRYPTO_FILES: &[(&str, &str)] = &[(
        "stdlib/crypto/crypto.finch",
        include_str!("../../../stdlib/crypto/crypto.finch"),
    )];
    const COMPRESS_FILES: &[(&str, &str)] = &[(
        "stdlib/compress/compress.finch",
        include_str!("../../../stdlib/compress/compress.finch"),
    )];
    const REGEX_FILES: &[(&str, &str)] = &[(
        "stdlib/regex/regex.finch",
        include_str!("../../../stdlib/regex/regex.finch"),
    )];
    const SQLITE_FILES: &[(&str, &str)] = &[(
        "stdlib/sqlite/sqlite.finch",
        include_str!("../../../stdlib/sqlite/sqlite.finch"),
    )];
    const HTTP_FILES: &[(&str, &str)] = &[(
        "stdlib/http/http.finch",
        include_str!("../../../stdlib/http/http.finch"),
    )];
    const REDIS_FILES: &[(&str, &str)] = &[(
        "stdlib/redis/redis.finch",
        include_str!("../../../stdlib/redis/redis.finch"),
    )];
    const POSTGRES_FILES: &[(&str, &str)] = &[(
        "stdlib/postgres/postgres.finch",
        include_str!("../../../stdlib/postgres/postgres.finch"),
    )];
    const SQL_FILES: &[(&str, &str)] = &[(
        "stdlib/sql/sql.finch",
        include_str!("../../../stdlib/sql/sql.finch"),
    )];
    const MYSQL_FILES: &[(&str, &str)] = &[(
        "stdlib/mysql/mysql.finch",
        include_str!("../../../stdlib/mysql/mysql.finch"),
    )];
    const TLS_FILES: &[(&str, &str)] = &[(
        "stdlib/tls/tls.finch",
        include_str!("../../../stdlib/tls/tls.finch"),
    )];
    const PROCESS_FILES: &[(&str, &str)] = &[(
        "stdlib/process/process.finch",
        include_str!("../../../stdlib/process/process.finch"),
    )];
    const URI_FILES: &[(&str, &str)] = &[(
        "stdlib/uri/uri.finch",
        include_str!("../../../stdlib/uri/uri.finch"),
    )];
    const CLI_FILES: &[(&str, &str)] = &[(
        "stdlib/cli/cli.finch",
        include_str!("../../../stdlib/cli/cli.finch"),
    )];
    const FMT_FILES: &[(&str, &str)] = &[(
        "stdlib/fmt/fmt.finch",
        include_str!("../../../stdlib/fmt/fmt.finch"),
    )];
    const IP_FILES: &[(&str, &str)] = &[(
        "stdlib/ip/ip.finch",
        include_str!("../../../stdlib/ip/ip.finch"),
    )];
    const DNS_FILES: &[(&str, &str)] = &[(
        "stdlib/dns/dns.finch",
        include_str!("../../../stdlib/dns/dns.finch"),
    )];
    const BITS_FILES: &[(&str, &str)] = &[(
        "stdlib/bits/bits.finch",
        include_str!("../../../stdlib/bits/bits.finch"),
    )];
    const TERM_FILES: &[(&str, &str)] = &[(
        "stdlib/term/term.finch",
        include_str!("../../../stdlib/term/term.finch"),
    )];

    match mid {
        ModuleId::STD_TASKS => Some(("tasks", TASKS_FILES)),
        ModuleId::STD_SYNC => Some(("sync", SYNC_FILES)),
        ModuleId::STD_STREAMS => Some(("streams", STREAMS_FILES)),
        ModuleId::STD_PATH => Some(("path", PATH_FILES)),
        ModuleId::STD_SHLEX => Some(("shlex", SHLEX_FILES)),
        ModuleId::STD_IO => Some(("io", IO_FILES)),
        ModuleId::STD_TIME => Some(("time", TIME_FILES)),
        ModuleId::STD_MATH => Some(("math", MATH_FILES)),
        ModuleId::STD_STRINGS => Some(("strings", STRINGS_FILES)),
        ModuleId::STD_COLLECTIONS => Some(("collections", COLLECTIONS_FILES)),
        ModuleId::STD_CODEC => Some(("codec", CODEC_FILES)),
        ModuleId::STD_TOML => Some(("toml", TOML_FILES)),
        ModuleId::STD_ASN1 => Some(("asn1", ASN1_FILES)),
        ModuleId::STD_ENCODING => Some(("encoding", ENCODING_FILES)),
        ModuleId::STD_BYTES => Some(("bytes", BYTES_FILES)),
        ModuleId::STD_MEM => Some(("mem", MEM_FILES)),
        ModuleId::STD_ITER => Some(("iter", ITER_FILES)),
        ModuleId::STD_RANGES => Some(("ranges", RANGES_FILES)),
        ModuleId::STD_ENDIAN => Some(("endian", ENDIAN_FILES)),
        ModuleId::STD_RANDOM => Some(("random", RANDOM_FILES)),
        ModuleId::STD_ARCHIVE => Some(("archive", ARCHIVE_FILES)),
        ModuleId::STD_TAR => Some(("tar", TAR_FILES)),
        ModuleId::STD_ZIP => Some(("zip", ZIP_FILES)),
        ModuleId::STD_UUID => Some(("uuid", UUID_FILES)),
        ModuleId::STD_BIGNUM => Some(("bignum", BIGNUM_FILES)),
        ModuleId::STD_DATETIME => Some(("datetime", DATETIME_FILES)),
        ModuleId::STD_LOG => Some(("log", LOG_FILES)),
        ModuleId::STD_TRACE => Some(("trace", TRACE_FILES)),
        ModuleId::STD_FS => Some(("fs", FS_FILES)),
        ModuleId::STD_TEMPFILE => Some(("tempfile", TEMPFILE_FILES)),
        ModuleId::STD_WATCH => Some(("watch", WATCH_FILES)),
        ModuleId::STD_HASH => Some(("hash", HASH_FILES)),
        ModuleId::STD_CRYPTO => Some(("crypto", CRYPTO_FILES)),
        ModuleId::STD_COMPRESS => Some(("compress", COMPRESS_FILES)),
        ModuleId::STD_REGEX => Some(("regex", REGEX_FILES)),
        ModuleId::STD_SQLITE => Some(("sqlite", SQLITE_FILES)),
        ModuleId::STD_HTTP => Some(("http", HTTP_FILES)),
        ModuleId::STD_REDIS => Some(("redis", REDIS_FILES)),
        ModuleId::STD_POSTGRES => Some(("postgres", POSTGRES_FILES)),
        ModuleId::STD_SQL => Some(("sql", SQL_FILES)),
        ModuleId::STD_MYSQL => Some(("mysql", MYSQL_FILES)),
        ModuleId::STD_TLS => Some(("tls", TLS_FILES)),
        ModuleId::STD_PROCESS => Some(("process", PROCESS_FILES)),
        ModuleId::STD_URI => Some(("uri", URI_FILES)),
        ModuleId::STD_CLI => Some(("cli", CLI_FILES)),
        ModuleId::STD_FMT => Some(("fmt", FMT_FILES)),
        ModuleId::STD_TERM => Some(("term", TERM_FILES)),
        ModuleId::STD_BITS => Some(("bits", BITS_FILES)),
        ModuleId::STD_IP => Some(("ip", IP_FILES)),
        ModuleId::STD_DNS => Some(("dns", DNS_FILES)),
        _ => None,
    }
}

/// Resolve only canonical files named by the toolchain's embedded manifest.
/// Editors also use this to group files in logical modules that share a
/// directory, for example math and collections under stdlib/core.
pub fn toolchain_manifest_member(path: &Path) -> Option<(ModuleId, &'static str)> {
    let (owner, _, contents) = toolchain_entry(&path.canonicalize().ok()?)?;
    Some((owner, contents))
}

fn toolchain_entry(file: &Path) -> Option<(ModuleId, &'static str, &'static str)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .ok()?;
    let relative = file.strip_prefix(&root).ok()?;
    STDLIB_MODULES.iter().find_map(|&(_, id)| {
        let (_, entries) = embedded_stdlib_sources(id)?;
        entries.iter().find_map(|&(source, contents)| {
            (Path::new(source) == relative).then_some((id, source, contents))
        })
    })
}

#[derive(Default)]
struct ToolchainSources {
    owners: Vec<ModuleId>,
    paths: HashSet<&'static str>,
}

/// A directory check may combine several genuine manifest entries in
/// stdlib/core. Reject the whole group on the first unrecognized file,
/// mismatched contents or directory change. Only editors can supply
/// unsaved text. Register each owner once, in manifest order.
fn trusted_toolchain_source(files: &[(String, String)], editor: bool) -> Option<ToolchainSources> {
    let mut owners = HashSet::new();
    let mut paths = HashSet::new();
    let mut directory = None;
    for (name, text) in files {
        let file = Path::new(name).canonicalize().ok()?;
        let (member, source, embedded) = toolchain_entry(&file)?;
        if !editor && embedded != text && fs::read_to_string(&file).as_ref().ok() != Some(text) {
            return None;
        }
        let parent = file.parent()?;
        if directory.as_deref().is_some_and(|dir| dir != parent) {
            return None;
        }
        directory = Some(parent.to_path_buf());
        owners.insert(member);
        paths.insert(source);
    }
    let owners = STDLIB_MODULES
        .iter()
        .filter_map(|&(_, id)| owners.remove(&id).then_some(id))
        .collect();
    Some(ToolchainSources { owners, paths })
}

/// Loads all `.finch` files from a directory tree into a [`PackageInput`],
/// applying Finch's directory-as-module rule (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`):
/// - All `.finch` files directly inside a directory share one module scope.
/// - Subdirectories are distinct modules (`sub`, `sub.nested`).
pub fn load_directory_input(
    root_dir: &Path,
    package_name: impl Into<String>,
) -> std::io::Result<PackageInput> {
    let pkg_name = package_name.into();
    let mut modules = Vec::new();
    collect_dir_modules(root_dir, &pkg_name, &mut modules)?;
    let root_module_name = pkg_name.clone();
    Ok(PackageInput {
        package_name: pkg_name,
        root_module_name,
        modules,
        external_modules: Vec::new(),
    })
}

fn collect_dir_modules(
    dir: &Path,
    mod_name: &str,
    out: &mut Vec<ModuleInput>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                && !name.starts_with('.')
                && name != "target"
            {
                subdirs.push((path, name));
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("finch") {
            let content = fs::read_to_string(&path)?;
            files.push((path.display().to_string(), content));
        }
    }

    if !files.is_empty() {
        out.push(ModuleInput {
            name: mod_name.to_string(),
            package_name: None,
            files,
        });
    }

    for (sub_path, sub_name) in subdirs {
        let child_mod = if mod_name.is_empty() || mod_name == "main" {
            sub_name
        } else {
            format!("{mod_name}.{sub_name}")
        };
        collect_dir_modules(&sub_path, &child_mod, out)?;
    }

    Ok(())
}

/// Parses all files in `input`, resolves module imports, and rejects cyclic imports.
pub fn load_package(
    input: &PackageInput,
    target: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_for(input, target, ImportGraph::Tests, bag)
}

/// Loads production dependencies, plus the selected package's inline tests
/// when requested. Discard inactive edges before lookup or cycle checking.
pub fn load_package_for(
    input: &PackageInput,
    target: TargetEnv<'_>,
    graph: ImportGraph,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_input(input, target, graph, false, bag)
}

/// Load unsaved editor buffers. Match toolchain members before resolving
/// imports so an overlay and its embedded copy cannot both declare a trait.
pub fn load_editor_package(
    input: &PackageInput,
    target: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_input(input, target, ImportGraph::Tests, true, bag)
}

fn load_package_input(
    input: &PackageInput,
    target: TargetEnv<'_>,
    graph: ImportGraph,
    editor: bool,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    let mut source_map = SourceMap::new();
    let mut modules: BTreeMap<ModuleId, LoadedModule> = BTreeMap::new();
    let mut module_by_name: HashMap<String, ModuleId> = HashMap::new();
    let mut external_modules: HashMap<ModuleId, ExternalModuleSummary> = HashMap::new();
    let mut package_ids: HashMap<String, PackageId> = HashMap::new();

    package_ids.insert("std".to_string(), PackageId::STD);
    package_ids.insert(input.package_name.clone(), PackageId::ROOT);
    let mut next_pkg: u32 = 2;

    // Register stdlib modules in name lookup.
    for &(name, mid) in STDLIB_MODULES {
        module_by_name.insert(name.to_string(), mid);
    }

    let mut next_mod = ModuleId::FIRST_USER;

    // Register external summaries first (intentionally shadowing stdlib names when
    // a package explicitly binds e.g. `[rust.math]`).
    for ext in &input.external_modules {
        let mid = ModuleId::new(next_mod);
        next_mod += 1;
        let _pkg_id = *package_ids
            .entry(ext.package_name.clone())
            .or_insert_with(|| {
                let id = PackageId::new(next_pkg);
                next_pkg += 1;
                id
            });
        module_by_name.insert(ext.module_name.clone(), mid);
        external_modules.insert(mid, ext.clone());
    }

    // A standalone toolchain edit replaces the corresponding embedded file
    // by canonical manifest path, even when the compiler binary predates it.
    // Multi-module packages still need complete embedded dependencies.
    let mut standalone_paths = HashSet::new();

    // Parse all Finch source modules.
    let mut root_module = ModuleId::new(next_mod);
    let mut user_module_names: HashSet<String> = HashSet::new();
    for mod_in in &input.modules {
        let mid = ModuleId::new(next_mod);
        next_mod += 1;
        if mod_in.name == input.root_module_name {
            root_module = mid;
        }
        let pkg_name = mod_in
            .package_name
            .clone()
            .unwrap_or_else(|| input.package_name.clone());
        let pkg_id = *package_ids.entry(pkg_name.clone()).or_insert_with(|| {
            let id = PackageId::new(next_pkg);
            next_pkg += 1;
            id
        });

        let mut parsed_files = Vec::with_capacity(mod_in.files.len());
        let mut raw_imports = Vec::new();
        let mut raw_test_imports = Vec::new();
        let include_tests = graph == ImportGraph::Tests && pkg_id == PackageId::ROOT;

        for (file_name, source) in &mod_in.files {
            let file_id: FileId = source_map.add_file(file_name.clone(), source.clone());
            let mut sf = parse_with_target(file_id, source, target, bag);
            sf.decls.retain(|decl| {
                if let DeclKind::Import(imp) = &decl.kind {
                    let imported = imp
                        .path
                        .segments
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if imp.is_test {
                        raw_test_imports.push((imported, imp.span));
                        return include_tests;
                    }
                    raw_imports.push((imported, imp.span));
                }
                include_tests || !matches!(&decl.kind, DeclKind::Func(f) if f.is_test)
            });
            parsed_files.push(sf);
        }

        let toolchain = trusted_toolchain_source(&mod_in.files, editor).unwrap_or_default();
        if input.modules.len() == 1 {
            standalone_paths = toolchain.paths;
        }
        // A bare toolchain directory can have the same name as the native
        // module it extends (e.g. io.File). Keep that import bound to the
        // predeclared module. Ordinary user modules retain self-import errors.
        let native_owner = input.modules.len() == 1
            && stdlib_module_id(&mod_in.name).is_some_and(|id| toolchain.owners.contains(&id));
        let prev_id = if native_owner {
            module_by_name.get(&mod_in.name).copied()
        } else {
            module_by_name.insert(mod_in.name.clone(), mid)
        };
        if !user_module_names.insert(mod_in.name.clone())
            || (prev_id.is_some() && stdlib_module_id(&mod_in.name).is_none())
        {
            bag.emit(
                Diagnostic::error(format!("duplicate module `{}`", mod_in.name)).with_code("E0201"),
            );
        }

        modules.insert(
            mid,
            LoadedModule {
                id: mid,
                trusted_toolchain: toolchain.owners,
                package_id: pkg_id,
                package_name: pkg_name,
                name: mod_in.name.clone(),
                files: parsed_files,
                raw_imports,
                raw_test_imports,
                resolved_imports: Vec::new(),
                resolved_test_imports: Vec::new(),
            },
        );
    }

    // Resolve import edges for user modules and queue any imported embedded stdlib modules.
    let mut pending_std: Vec<ModuleId> = Vec::new();
    for loaded in modules.values_mut() {
        let mut seen = HashSet::new();
        let include_tests = graph == ImportGraph::Tests && loaded.package_id == PackageId::ROOT;
        let ordinary = loaded.raw_imports.iter().map(|edge| (edge, false));
        let tests = loaded
            .raw_test_imports
            .iter()
            .filter(|_| include_tests)
            .map(|edge| (edge, true));
        for ((imp_name, span), test_only) in ordinary.chain(tests) {
            if let Some(&target_id) = module_by_name.get(imp_name) {
                if target_id == loaded.id {
                    bag.emit(
                        Diagnostic::error(format!("module `{}` cannot import itself", loaded.name))
                            .with_code("E0202")
                            .with_primary_label(*span, "self-import is not allowed"),
                    );
                } else if seen.insert(target_id) {
                    if test_only {
                        loaded.resolved_test_imports.push(target_id);
                    } else {
                        loaded.resolved_imports.push(target_id);
                    }
                    if embedded_stdlib_sources(target_id).is_some() {
                        pending_std.push(target_id);
                    }
                }
            } else {
                bag.emit(
                    Diagnostic::error(format!("unknown module `{imp_name}`"))
                        .with_code("E0203")
                        .with_primary_label(*span, "no module with this name found"),
                );
            }
        }
    }

    // On-demand transitive loading of embedded pure-Finch standard library modules.
    let mut loaded_std: HashSet<ModuleId> = HashSet::new();
    while let Some(std_mid) = pending_std.pop() {
        if !loaded_std.insert(std_mid) {
            continue;
        }
        let Some((mod_name, embedded_files)) = embedded_stdlib_sources(std_mid) else {
            continue;
        };

        let files_to_load: Vec<(&'static str, &'static str)> = embedded_files
            .iter()
            .copied()
            .filter(|(path, _)| !standalone_paths.contains(*path))
            .collect();
        if files_to_load.is_empty() {
            continue;
        }

        let mut parsed_files = Vec::with_capacity(files_to_load.len());
        let mut raw_imports = Vec::new();

        for (virt_path, src) in files_to_load {
            let file_id: FileId = source_map.add_file(virt_path.to_string(), src.to_string());
            let mut sf = parse_with_target(file_id, src, target, bag);
            // A client never imports the standard library's private test graph.
            sf.decls.retain(|decl| match &decl.kind {
                DeclKind::Func(f) => !f.is_test,
                DeclKind::Import(imp) => !imp.is_test,
                _ => true,
            });
            for decl in &sf.decls {
                if let DeclKind::Import(imp) = &decl.kind {
                    let imported = imp
                        .path
                        .segments
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    raw_imports.push((imported, imp.span));
                }
            }
            parsed_files.push(sf);
        }

        let mut seen = HashSet::new();
        let mut resolved_imports = Vec::new();
        for (imp_name, span) in &raw_imports {
            if let Some(target_id) = stdlib_module_id(imp_name) {
                // Embedded stdlib files may self-import their own module (e.g. `import io`
                // inside `stdlib/io/io.finch` to call `io.File.open`); omit self-edges
                // from `resolved_imports` so topological ordering remains acyclic.
                if target_id != std_mid && seen.insert(target_id) {
                    resolved_imports.push(target_id);
                    if embedded_stdlib_sources(target_id).is_some() {
                        pending_std.push(target_id);
                    }
                }
            } else {
                bag.emit(
                    Diagnostic::error(format!("unknown stdlib module `{imp_name}`"))
                        .with_code("E0203")
                        .with_primary_label(
                            *span,
                            "no standard library module with this name found",
                        ),
                );
            }
        }

        modules.insert(
            std_mid,
            LoadedModule {
                id: std_mid,
                trusted_toolchain: vec![std_mid],
                package_id: PackageId::STD,
                package_name: "std".to_string(),
                name: mod_name.to_string(),
                files: parsed_files,
                raw_imports,
                raw_test_imports: Vec::new(),
                resolved_imports,
                resolved_test_imports: Vec::new(),
            },
        );
    }

    // Verify import graph is acyclic and compute topological order.
    let topo_order = check_acyclic_imports(&modules, bag);

    LoadedPackage {
        package_id: PackageId::ROOT,
        package_name: input.package_name.clone(),
        root_module,
        source_map,
        modules,
        module_by_name,
        external_modules,
        package_ids,
        topo_order,
    }
}

/// DFS cycle detection + topological sort over user modules.
fn check_acyclic_imports(
    modules: &BTreeMap<ModuleId, LoadedModule>,
    bag: &mut DiagnosticBag,
) -> Vec<ModuleId> {
    // 0 = unvisited, 1 = visiting, 2 = done
    let mut state: HashMap<ModuleId, u8> = HashMap::new();
    let mut stack: Vec<ModuleId> = Vec::new();
    let mut order: Vec<ModuleId> = Vec::new();
    let mut reported_cycles: HashSet<(ModuleId, ModuleId)> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        u: ModuleId,
        modules: &BTreeMap<ModuleId, LoadedModule>,
        state: &mut HashMap<ModuleId, u8>,
        stack: &mut Vec<ModuleId>,
        order: &mut Vec<ModuleId>,
        reported: &mut HashSet<(ModuleId, ModuleId)>,
        bag: &mut DiagnosticBag,
    ) {
        state.insert(u, 1);
        stack.push(u);
        if let Some(m) = modules.get(&u) {
            for &v in m.resolved_imports.iter().chain(&m.resolved_test_imports) {
                if v == u {
                    continue;
                }
                let Some(target_mod) = modules.get(&v) else {
                    continue;
                };
                let span = m
                    .raw_imports
                    .iter()
                    .chain(&m.raw_test_imports)
                    .find(|(name, _)| name == &target_mod.name)
                    .map(|(_, sp)| *sp)
                    .unwrap_or(Span::DUMMY);
                match state.get(&v).copied().unwrap_or(0) {
                    0 => dfs(v, modules, state, stack, order, reported, bag),
                    1 => {
                        let edge = if u < v { (u, v) } else { (v, u) };
                        if reported.insert(edge) {
                            let cycle_start = stack.iter().position(|&id| id == v).unwrap_or(0);
                            let mut names: Vec<String> = stack[cycle_start..]
                                .iter()
                                .filter_map(|id| modules.get(id).map(|lm| lm.name.clone()))
                                .collect();
                            names.push(target_mod.name.clone());
                            bag.emit(
                                Diagnostic::error(format!(
                                    "cyclic module import detected: {}",
                                    names.join(" -> ")
                                ))
                                .with_code("E0204")
                                .with_primary_label(span, "creates an import cycle"),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        stack.pop();
        state.insert(u, 2);
        order.push(u);
    }

    for &mid in modules.keys() {
        if state.get(&mid).copied().unwrap_or(0) == 0 {
            dfs(
                mid,
                modules,
                &mut state,
                &mut stack,
                &mut order,
                &mut reported_cycles,
                bag,
            );
        }
    }
    order
}
