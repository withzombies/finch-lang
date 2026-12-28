//! Regression tests for Wave 1A semantic analyzer fixes:
//! 1. Exhaustive `Drop.drop()` self-resurrection check via `visit::Visitor` (`E0431`).
//! 2. Unified associated-type projection normalization & fast path (`E0245` / `E0246`).
//! 3. Complete public visibility-leak checks (`E0229`) across classes, actors, computed
//!    properties, type aliases, trait method signatures, and `pub let` constants.
//! 4. Structural `TypeFacts::can_transfer` caching (including across `.meta` imports) and
//!    parameter-type scoped `http.BodyReader` callback non-escape (`E0444`).
//! 5. Span-independent `.meta` generic/default body fingerprinting and streaming module
//!    fingerprint recomputation.

use finch_sema::assoc::WhereEnv;
use finch_sema::{
    DiagnosticBag, ModuleInput, PackageInput, SemaConfig, SendCondition, Span, SupportedTarget, Ty,
    analyze_loaded_package, check_package, check_source, module_loader,
};

fn assert_ok(src: &str) -> finch_sema::SemaOutput {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
    out
}

fn assert_reject_code_at(src: &str, expected_code: &str, expected_span_snippet: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection `{expected_code}` on `{expected_span_snippet}`, but program passed!"
    );
    let matched = out.diagnostics.diagnostics().iter().any(|d| {
        if d.code.map(|c| c.as_str()) != Some(expected_code) {
            return false;
        }
        d.labels.iter().any(|l| {
            let start = l.span.start.raw() as usize;
            let end = l.span.end.raw() as usize;
            src.get(start..end)
                .is_some_and(|slice| slice.contains(expected_span_snippet))
        })
    });
    assert!(
        matched,
        "expected diagnostic `{expected_code}` covering `{expected_span_snippet}`, got:\n{:#?}",
        out.diagnostics.diagnostics()
    );
}

// ============================================================================
// 1. Exhaustive `Drop.drop()` Self-Resurrection Check (`E0431`)
// ============================================================================

#[test]
fn drop_allows_direct_self_field_reads_writes_and_field_method_calls() {
    assert_ok(
        r#"
class Slot {
    let count: Atomic<Int> = Atomic(0)
}

impl Slot {
    func disable() {
        _ = self.count.add(1)
    }
}

class GuardedResource {
    var active: Bool = true
    let id: Int = 7
    let slot: Slot = Slot()
}

impl Drop for GuardedResource {
    func drop() {
        guard self.active else {
            return
        }
        if self.id > 0 {
            let msg = f"releasing {self.id}"
            let _ = msg
            self.slot.disable()
        }
        self.active = false
    }
}
"#,
    );
}

#[test]
fn drop_rejects_self_resurrection_across_conditions_fstrings_props_and_funcrefs() {
    // `if` condition passing `self`
    assert_reject_code_at(
        r#"
class Token { var active: Bool = true }
func inspect(_ t: Token) -> Bool { t.active }
impl Drop for Token {
    func drop() {
        if inspect(self) {
            self.active = false
        }
    }
}
"#,
        "E0431",
        "self",
    );

    // `guard` condition passing `self`
    assert_reject_code_at(
        r#"
class Token { var active: Bool = true }
func inspect(_ t: Token) -> Bool { t.active }
impl Drop for Token {
    func drop() {
        guard inspect(self) else { return }
        self.active = false
    }
}
"#,
        "E0431",
        "self",
    );

    // `match` guard passing `self`
    assert_reject_code_at(
        r#"
class Token { var active: Bool = true }
func inspect(_ t: Token) -> Bool { t.active }
impl Drop for Token {
    func drop() {
        match 1 {
            case let x if inspect(self) => { let _ = x }
            case _ => {}
        }
    }
}
"#,
        "E0431",
        "self",
    );

    // Interpolated f-string `f"{self}"`
    assert_reject_code_at(
        r#"
class Token { let id: Int = 1 }
impl Display for Token {
    func description() -> String { f"{self.id}" }
}
impl Drop for Token {
    func drop() {
        let _ = f"leaked: {self}"
    }
}
"#,
        "E0431",
        "self",
    );

    // Computed property access on `self`
    assert_reject_code_at(
        r#"
class Token {
    let id: Int = 1
    var tag: Int { self.id + 1 }
}
impl Drop for Token {
    func drop() {
        let _ = self.tag
    }
}
"#,
        "E0431",
        "self",
    );

    // Bound method reference (`FuncRef`) on `self`
    assert_reject_code_at(
        r#"
class Token { var active: Bool = true }
impl Token {
    func clear() { self.active = false }
}
impl Drop for Token {
    func drop() {
        let fnRef = self.clear
        let _ = fnRef
    }
}
"#,
        "E0431",
        "self",
    );

    // Dictionary literal, tuple projection, and index operand containing `self`
    assert_reject_code_at(
        r#"
class Token { let id: Int = 1 }
impl Drop for Token {
    func drop() {
        let _ = [1: self]
    }
}
"#,
        "E0431",
        "self",
    );
    assert_reject_code_at(
        r#"
class Token { let id: Int = 1 }
impl Drop for Token {
    func drop() {
        let _ = (self, 1).0
    }
}
"#,
        "E0431",
        "self",
    );
}

// ============================================================================
// 2. Associated-Type Projection Normalization Unification & Fast Path
// ============================================================================

#[test]
fn nested_associated_type_projections_normalize_with_cache_and_equivalences() {
    assert_ok(
        r#"
trait Source {
    associatedtype Item
    func fetch() -> Self.Item
}

struct NumSource { let n: Int }
impl Source for NumSource {
    func fetch() -> Int { self.n }
}

struct ArraySource<S: Source> { let inner: S }
impl<S: Source> Source for ArraySource<S> {
    func fetch() -> [S.Item] { [self.inner.fetch()] }
}

func wrapItems<S: Source>(_ s: S) -> Result<[S.Item?], String> where S.Item == Int {
    let v: Int = s.fetch()
    return .ok([.some(v)])
}

func main() {
    let nested = ArraySource(inner: NumSource(n: 42))
    let items: [Int] = nested.fetch()
    assert(items.count == 1)
    let wrapped = wrapItems(NumSource(n: 7))
    assert(wrapped.isOk)
}
"#,
    );

    // Also verify `WhereEnv::normalize_checked` directly populates `proj_cache`
    // and records cache hits when projections are nested inside outer constructors.
    let input = PackageInput::single_file(
        "proj.finch",
        r#"
trait Source {
    associatedtype Item
    func fetch() -> Self.Item
}
struct NumSource {}
impl Source for NumSource {
    func fetch() -> Int { 1 }
}
"#,
    );
    let mut bag = DiagnosticBag::new();
    let loaded = module_loader::load_package(
        &input,
        finch_syntax::TargetEnv {
            os: "macos",
            arch: "arm64",
        },
        &mut bag,
    );
    let mut analysis = analyze_loaded_package(&loaded, &mut bag);
    assert!(!bag.has_errors());

    let (&trait_def, _) = analysis
        .ctx
        .traits
        .iter()
        .find(|(_, t)| t.name == "Source")
        .unwrap();
    let (&struct_def, _) = analysis
        .ctx
        .structs
        .iter()
        .find(|(_, s)| s.name == "NumSource")
        .unwrap();

    let proj = Ty::AssocProj {
        base: Box::new(Ty::Struct {
            def: struct_def,
            args: vec![],
        }),
        trait_def,
        assoc_name: "Item".to_string(),
    };
    let nested = Ty::result(
        Ty::array(Ty::optional(proj.clone())),
        Ty::func(vec![proj], Ty::Void),
    );

    let mut env = WhereEnv::default();
    let before_hits = analysis.ctx.metrics.assoc_projection_cache_hits;
    let norm = env.normalize_checked(&mut analysis.ctx, &nested, Span::DUMMY, &mut bag);
    assert!(!bag.has_errors());
    assert_eq!(
        norm,
        Ty::result(
            Ty::array(Ty::optional(Ty::int())),
            Ty::func(vec![Ty::int()], Ty::Void),
        )
    );
    // Second occurrence of `NumSource.Item` inside `(NumSource.Item) -> Void` hits `staged_cache`,
    // and another `normalize_checked` call hits `proj_cache`.
    let norm2 = env.normalize_checked(&mut analysis.ctx, &nested, Span::DUMMY, &mut bag);
    assert_eq!(norm2, norm);
    assert!(analysis.ctx.metrics.assoc_projection_cache_hits >= before_hits + 3);
}

#[test]
fn reject_cyclic_and_diverging_nested_associated_type_projections() {
    // Nested self-cycle `Node.Next -> [Node.Next]`
    assert_reject_code_at(
        r#"
trait Step {
    associatedtype Next
    func step() -> Self.Next
}

struct Node {}

impl Step for Node {
    func step() -> [Node.Next] { [] }
}
"#,
        "E0246",
        "impl Step for Node",
    );

    // Mutual nested cycle `A.Next -> B.Next?` and `B.Next -> Result<A.Next, String>`
    assert_reject_code_at(
        r#"
trait Step {
    associatedtype Next
    func step() -> Self.Next
}

struct A {}
struct B {}

impl Step for A {
    func step() -> B.Next? { nil }
}

impl Step for B {
    func step() -> Result<A.Next, String> { .err("cycle") }
}
"#,
        "E0246",
        "impl Step for A",
    );

    // Unbounded expanding projection depth `Grow<T>.Next -> [Grow<Grow<T>>.Next]` -> E0245
    assert_reject_code_at(
        r#"
trait Step {
    associatedtype Next
    func step() -> Self.Next
}

struct Grow<T> {}

impl<T: Step> Step for Grow<T> {
    func step() -> [Grow<Grow<T>>.Next] { [] }
}
"#,
        "E0245",
        "impl<T: Step> Step for Grow<T>",
    );
}

// ============================================================================
// 3. Public Visibility-Leak Check Completeness (`E0229`)
// ============================================================================

#[test]
fn visibility_allows_private_internals_on_public_types_and_private_declarations() {
    assert_ok(
        r#"
enum Secret: Equatable, Debug {
    case hidden
}

typealias LocalSecret = Secret

trait InternalExporter {
    func readSecret() -> Secret
}

let defaultSecret: Secret = .hidden

pub struct PublicRecord {
    pub let label: String
    let secret: Secret = .hidden
    var internalSecret: Secret { self.secret }
}

pub class PublicHandle {
    pub let id: Int
    var secret: Secret = .hidden
    var internalSecret: Secret { self.secret }
}

pub actor PublicWorker {
    var secret: Secret = .hidden
}
"#,
    );
}

#[test]
fn reject_visibility_leaks_on_classes_actors_props_aliases_traits_and_module_lets() {
    // `pub class` public stored field leaking private type
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub class Client {
    pub let secret: Secret
}
"#,
        "E0229",
        "pub let secret: Secret",
    );

    // `pub actor` public stored field leaking private type
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub actor Desk {
    pub let secret: Secret
}
"#,
        "E0229",
        "pub let secret: Secret",
    );

    // Public computed property on `pub struct` and `pub class` leaking private type
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub struct Report {
    pub let count: Int
    pub var secret: Secret { Secret(code: self.count) }
}
"#,
        "E0229",
        "pub var secret: Secret",
    );
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub class Session {
    pub var secret: Secret { Secret(code: 1) }
}
"#,
        "E0229",
        "pub var secret: Secret",
    );

    // `pub typealias` leaking private type
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub typealias ExportedSecret = [Secret]?
"#,
        "E0229",
        "pub typealias ExportedSecret",
    );

    // `pub trait` method parameter and return type leaking private type
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub trait CodecHook {
    func inspect(_ item: Secret) -> Int
}
"#,
        "E0229",
        "_ item: Secret",
    );
    assert_reject_code_at(
        r#"
struct Secret { let code: Int }
pub trait CodecProducer {
    func make() -> Secret
}
"#,
        "E0229",
        "func make() -> Secret",
    );

    // `pub let` module constant (both annotated and unannotated!)
    assert_reject_code_at(
        r#"
enum Secret { case token }
pub let exportedToken: Secret = .token
"#,
        "E0229",
        "pub let exportedToken",
    );
    assert_reject_code_at(
        r#"
enum Secret { case token }
pub let exportedService = Service<Secret>()
"#,
        "E0229",
        "pub let exportedService",
    );
}

#[test]
fn a_leaked_private_trait_is_shown_where_it_is_declared() {
    // Behind `any` and as the owner of an associated type, and inside
    // another type as well as at the top.
    for exposed in [
        "pub func make() -> any Hidden { Plain() }",
        "pub func all() -> [(any Hidden)?] { [] }",
        "pub func first<T: Hidden>(_ value: T) -> T.Part { value.part() }",
    ] {
        let src = format!(
            r#"
trait Hidden {{
    type Part
    func part() -> Part
}}
struct Plain: Hidden {{
    func part() -> Int {{ 1 }}
}}
{exposed}
"#
        );
        let out = check_source("test.finch", &src);
        let covers = |span: Span, text: &str| {
            let (start, end) = (span.start.raw() as usize, span.end.raw() as usize);
            src.get(start..end).is_some_and(|part| part.contains(text))
        };
        let diagnostics = out.diagnostics.diagnostics();
        let leak = diagnostics.iter().find(|d| {
            d.code.map(|c| c.as_str()) == Some("E0229")
                && d.message.contains("exposes private trait `Hidden`")
        });
        let leak = leak.unwrap_or_else(|| panic!("no E0229 for `{exposed}`: {diagnostics:#?}"));
        let has = |message: &str, text: &str| {
            leak.labels
                .iter()
                .any(|l| l.message.as_deref() == Some(message) && covers(l.span, text))
        };
        assert!(
            has("exposes private trait `Hidden`", "pub func"),
            "{leak:#?}"
        );
        assert!(has("declared private here", "trait Hidden"), "{leak:#?}");
    }
}

// ============================================================================
// 4. `TypeFacts::can_transfer` Cache & Scoped Callback `BodyReader` Non-Escape
// ============================================================================

#[test]
fn generic_type_facts_can_transfer_cached_and_preserved_across_meta_imports() {
    let lib_out = assert_ok(
        r#"
pub class Parcel<T> {
    pub var item: T
}

pub class NonTransferableBox<T> {
    pub var item: T
    var hook: () -> Int = { 0 }
}
"#,
    );

    let summary = lib_out
        .emit_module_summary(lib_out.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    let parcel_entry = summary.types.iter().find(|t| t.name == "Parcel").unwrap();
    assert!(
        *parcel_entry.facts.send_condition() == SendCondition::Never
            && parcel_entry.facts.can_transfer,
        "generic mutable `Parcel<T>` must record `Never` and `can_transfer: true`, got {:?}",
        parcel_entry.facts
    );
    let pinned_entry = summary
        .types
        .iter()
        .find(|t| t.name == "NonTransferableBox")
        .unwrap();
    assert!(
        !pinned_entry.facts.can_transfer,
        "`NonTransferableBox<T>` holding unrestricted closure must block transfer"
    );

    let mut ext = summary.to_external_module_summary();
    ext.module_name = "boxes".to_string();

    // Accepted: moving `boxes.Parcel<Int>` across tasks via `.meta` import!
    let ok_client = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    r#"
import boxes
func consume(_ p: boxes.Parcel<Int>) -> Int { 1 }
func dispatch(_ p: boxes.Parcel<Int>) {
    par let r = consume(move p)
    assert(r == 1)
}
"#
                    .to_string(),
                )],
            }],
            external_modules: vec![ext.clone()],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        ok_client.is_ok(),
        "moving imported `Parcel<Int>` should succeed, got:\n{:#?}",
        ok_client.diagnostics.diagnostics()
    );

    // Rejected (`E0418`): moving `boxes.Parcel<() -> Int>` or `boxes.NonTransferableBox<Int>`!
    let bad_arg_client = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    r#"
import boxes
func consume(_ p: boxes.Parcel<() -> Int>) -> Int { 1 }
func dispatch(_ p: boxes.Parcel<() -> Int>) {
    par let r = consume(move p)
    let _ = r
}
"#
                    .to_string(),
                )],
            }],
            external_modules: vec![ext.clone()],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        bad_arg_client
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0418")),
        "expected E0418 when moving `Parcel<() -> Int>`, got:\n{:#?}",
        bad_arg_client.diagnostics.diagnostics()
    );

    let bad_box_client = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    r#"
import boxes
func consume(_ p: boxes.NonTransferableBox<Int>) -> Int { 1 }
func dispatch(_ p: boxes.NonTransferableBox<Int>) {
    par let r = consume(move p)
    let _ = r
}
"#
                    .to_string(),
                )],
            }],
            external_modules: vec![ext],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        bad_box_client
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0418")),
        "expected E0418 when moving `NonTransferableBox<Int>`, got:\n{:#?}",
        bad_box_client.diagnostics.diagnostics()
    );
}

#[test]
fn custom_wrapper_passing_http_body_reader_to_callback_enforces_e0444_non_escape() {
    // Accepted: custom wrapper forwarding `BodyReader` as parameter 0 of a user callback
    assert_ok(
        r#"
import http
import io

func withBodyChunk<T>(
    _ stream: http.ResponseStream,
    _ run: (http.BodyReader) -> Result<T, io.IOError>
) -> Result<T, io.IOError> {
    stream.use { _, reader in run(reader) }
}

func readCount(_ reader: http.BodyReader) -> Result<Int, io.IOError> {
    .ok((reader.read(32)?).count)
}

func check(_ stream: http.ResponseStream, _ stream2: http.ResponseStream) -> Result<Int, io.IOError> {
    let a = withBodyChunk(stream) { reader in
        let bytes = reader.read(16)?
        return .ok(bytes.count)
    }?
    let b = withBodyChunk(stream2, readCount)?
    return .ok(a + b)
}
"#,
    );

    // Reject (`E0444`): returning `BodyReader` directly from custom wrapper callback
    assert_reject_code_at(
        r#"
import http
import io

func withBodyChunk<T>(
    _ stream: http.ResponseStream,
    _ run: (http.BodyReader) -> Result<T, io.IOError>
) -> Result<T, io.IOError> {
    stream.use { _, reader in run(reader) }
}

func leak(_ stream: http.ResponseStream) -> Result<http.BodyReader, io.IOError> {
    withBodyChunk(stream) { reader in
        return .ok(reader)
    }
}
"#,
        "E0444",
        ".ok(reader)",
    );

    // Reject (`E0444`): storing `BodyReader` into an outer `var` inside custom wrapper callback
    assert_reject_code_at(
        r#"
import http
import io

func withBodyChunk<T>(
    _ stream: http.ResponseStream,
    _ run: (http.BodyReader) -> Result<T, io.IOError>
) -> Result<T, io.IOError> {
    stream.use { _, reader in run(reader) }
}

func leakToVar(_ stream: http.ResponseStream) -> Result<Int, io.IOError> {
    var saved: http.BodyReader? = nil
    let res = withBodyChunk(stream) { reader in
        saved = .some(reader)
        return .ok(1)
    }
    let _ = saved
    return res
}
"#,
        "E0444",
        ".some(reader)",
    );

    // Reject (`E0444`): passing a `FuncRef` that returns `BodyReader` to custom wrapper
    assert_reject_code_at(
        r#"
import http
import io

func withBodyChunk<T>(
    _ stream: http.ResponseStream,
    _ run: (http.BodyReader) -> Result<T, io.IOError>
) -> Result<T, io.IOError> {
    stream.use { _, reader in run(reader) }
}

func steal(_ reader: http.BodyReader) -> Result<http.BodyReader, io.IOError> {
    .ok(reader)
}

func leakViaFuncRef(_ stream: http.ResponseStream) -> Result<http.BodyReader, io.IOError> {
    withBodyChunk(stream, steal)
}
"#,
        "E0444",
        "steal",
    );
}

#[test]
fn a_block_in_an_enum_case_may_hand_its_body_reader_to_stored_handlers() {
    // The handler is only known at run time, so nothing can prove what it keeps.
    // The server closes the reader when the block ends.
    let handlers = r#"
import http
import io
import time

struct Arrival {
    let source: http.BodyReader?
}

class Kernel {
    let answer: ((http.Request, Arrival) -> http.Answer) & Send
}

impl http.HttpHandler for Kernel {
    func handle(_ request: http.Request) -> http.Response { http.Response.statusOnly(500) }

    func begin(_ request: http.Request) -> http.Intake {
        .receive(atMost: 100, within: time.Duration.seconds(1)) { body in
            .ok(self.answer(request, Arrival(source: .some(body))))
        }
    }
}
"#;
    assert_ok(handlers);

    // Reject: such a block was not checked, so its result may still hold the reader.
    let unpacked = r#"
import http
import io

enum Job {
    case read((http.BodyReader) -> Result<http.BodyReader, io.IOError>)
}

func leak(_ stream: http.ResponseStream) -> Result<http.BodyReader, io.IOError> {
    let job = Job.read({ body in .ok(body) })
    match job {
        case let .read(run) => stream.use { _, reader in run(reader) }
    }
}
"#;
    assert_reject_code_at(unpacked, "E0444", "run(reader)");
}

#[test]
fn a_type_that_holds_a_body_reader_is_an_ordinary_value() {
    // A layer of a web framework gets the rest of the chain and returns its answer.
    assert_ok(
        r#"
import http

struct Next {
    let source: http.BodyReader?
    let endpoint: (http.Request) -> http.Answer
}

impl Next {
    func call(_ request: http.Request) -> http.Answer { (self.endpoint)(request) }
}

func layer(_ run: (http.Request, Next) -> http.Answer) -> (http.Request, Next) -> http.Answer { run }

func passing() -> (http.Request, Next) -> http.Answer {
    layer { request, next in next.call(request) }
}
"#,
    );

    // Reject: a wrapper made inside the block still holds the borrowed reader.
    let wrapped = r#"
import http
import io

struct Holder {
    let source: http.BodyReader
}

func leak(_ stream: http.ResponseStream) -> Result<Holder, io.IOError> {
    stream.use { _, reader in .ok(Holder(source: reader)) }
}
"#;
    assert_reject_code_at(wrapped, "E0444", ".ok(Holder(source: reader))");
}

// ============================================================================
// 5. Span-Independent `.meta` Generic Body Fingerprinting & Streaming Hasher
// ============================================================================

#[test]
fn meta_generic_body_fingerprint_is_span_independent_and_change_sensitive() {
    let base_src = r#"
pub trait Combiner {
    func combine(_ a: Int, _ b: Int) -> Int {
        a + b + 10
    }
}

pub func scaleAndTag<T>(_ item: T, factor: Int) -> (T, String) {
    let doubled = factor * 2
    let label = f"n={doubled}"
    return (item, label)
}
"#;

    let shifted_src = r#"
// Leading banner comment shifting every byte offset in the file!
// Second comment line with plenty of padding.



pub trait Combiner {
    // Extra comment inside trait declaration
    func combine(_ a: Int, _ b: Int) -> Int {

        a + b + 10
    }
}


pub func scaleAndTag<T>(_ item: T, factor: Int) -> (T, String) {
    // Extra comment inside generic function body
    let doubled =   factor * 2
    let label = f"n={doubled}"

    return (item, label)
}
"#;

    let op_changed_src = r#"
pub trait Combiner {
    func combine(_ a: Int, _ b: Int) -> Int {
        a + b + 10
    }
}

pub func scaleAndTag<T>(_ item: T, factor: Int) -> (T, String) {
    let doubled = factor + 2
    let label = f"n={doubled}"
    return (item, label)
}
"#;

    let lit_changed_src = r#"
pub trait Combiner {
    func combine(_ a: Int, _ b: Int) -> Int {
        a + b + 11
    }
}

pub func scaleAndTag<T>(_ item: T, factor: Int) -> (T, String) {
    let doubled = factor * 2
    let label = f"n={doubled}"
    return (item, label)
}
"#;

    let summary_of = |src: &str| {
        let out = assert_ok(src);
        let sum = out
            .emit_module_summary(out.package.root_module, SupportedTarget::MacOsArm64)
            .unwrap();
        sum.verify_compatibility(SupportedTarget::MacOsArm64)
            .unwrap();
        let json = sum.to_json().unwrap();
        let roundtrip = finch_sema::ModuleSummary::from_json(&json).unwrap();
        roundtrip
            .verify_compatibility(SupportedTarget::MacOsArm64)
            .unwrap();
        assert_eq!(sum, roundtrip);
        sum
    };

    let base = summary_of(base_src);
    let shifted = summary_of(shifted_src);
    let op_changed = summary_of(op_changed_src);
    let lit_changed = summary_of(lit_changed_src);

    assert_eq!(base.templates.len(), 2);
    assert_eq!(
        base.templates, shifted.templates,
        "shifting spans via comments/whitespace must preserve every template `body_fingerprint`"
    );
    assert_eq!(base.identity.fingerprint, shifted.identity.fingerprint);
    assert!(!shifted.invalidates_downstream(&base));

    let fn_fp = |s: &finch_sema::ModuleSummary| {
        s.templates
            .iter()
            .find(|t| !t.is_trait_default)
            .unwrap()
            .body_fingerprint
    };
    let trait_fp = |s: &finch_sema::ModuleSummary| {
        s.templates
            .iter()
            .find(|t| t.is_trait_default)
            .unwrap()
            .body_fingerprint
    };

    assert_ne!(
        fn_fp(&base),
        fn_fp(&op_changed),
        "changing `*` to `+` in generic body must change `body_fingerprint`"
    );
    assert_eq!(trait_fp(&base), trait_fp(&op_changed));
    assert!(op_changed.invalidates_downstream(&base));

    assert_ne!(
        trait_fp(&base),
        trait_fp(&lit_changed),
        "changing `10` to `11` in trait default body must change `body_fingerprint`"
    );
    assert_eq!(fn_fp(&base), fn_fp(&lit_changed));
    assert!(lit_changed.invalidates_downstream(&base));
}

#[allow(clippy::unwrap_used)]
fn compile_meta_external(module_name: &str, src: &str) -> finch_sema::ExternalModuleSummary {
    let pkg = PackageInput {
        package_name: module_name.to_string(),
        root_module_name: module_name.to_string(),
        modules: vec![ModuleInput {
            name: module_name.to_string(),
            package_name: Some(module_name.to_string()),
            files: vec![(format!("{module_name}.finch"), src.to_string())],
        }],
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    };
    let out = check_package(&pkg, SemaConfig::default());
    assert!(
        !out.diagnostics.has_errors(),
        "expected upstream `{module_name}` to compile cleanly, got: {:#?}",
        out.diagnostics.diagnostics()
    );
    let summary = out
        .emit_module_summary(out.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    let json = summary.to_json().unwrap();
    let roundtrip = finch_sema::ModuleSummary::from_json(&json).unwrap();
    roundtrip
        .verify_compatibility(SupportedTarget::MacOsArm64)
        .unwrap();
    roundtrip.to_external_module_summary()
}

#[test]
fn meta_import_preserves_constants_enum_defaults_struct_fields_and_derived_equality() {
    let config_ext = compile_meta_external(
        "config",
        r#"
pub struct Endpoint: Equatable, Hashable, Debug {
    pub let host: String = "127.0.0.1"
    pub let port: Int = 8080
}

impl Endpoint {
    pub static let loopback = Endpoint(host: "localhost", port: 9000)
}

pub enum Mode: Equatable, Hashable, Debug {
    case fast
    case retry(attempts: Int = 3, tag: String = "default")
}

pub let defaultEndpoint = Endpoint()
pub let defaultMode: Mode = .retry()

pub func connect(
    to endpoint: Endpoint = Endpoint.loopback,
    mode: Mode = .retry(attempts: 5),
    tags: [String] = ["a", "b"]
) -> Int {
    return endpoint.port + tags.count
}
"#,
    );

    let downstream_src = r#"
import config

pub let sameLoopback = config.Endpoint.loopback == config.Endpoint(host: "localhost", port: 9000)
pub let sameDefault = config.defaultEndpoint == config.Endpoint(host: "127.0.0.1", port: 8080)
pub let sameRetry = config.defaultMode == config.Mode.retry(attempts: 3, tag: "default")
pub let diffRetry = config.defaultMode == config.Mode.fast
pub let sameDict = [config.defaultEndpoint: "home"] == [config.Endpoint(): "home"]

pub func withTables(
    routes: [config.Endpoint: String] = [config.defaultEndpoint: "home", config.Endpoint.loopback: "admin"],
    modeTable: [config.Mode: Int] = [config.Mode.fast: 1, config.Mode.retry(tag: "alt"): 2]
) -> Int {
    return routes.count + modeTable.count
}

pub func exercise() -> Int {
    let custom = config.Endpoint(port: 443).copy(host: "example.com")
    let partialMode = config.Mode.retry(tag: "custom")
    let matched = match partialMode {
        case .fast => 0
        case let .retry(attempts, tag) => attempts + tag.utf8.count
    }
    return config.connect() + config.connect(to: custom) + matched + withTables()
}
"#;

    let pkg = PackageInput {
        package_name: "app".to_string(),
        root_module_name: "main".to_string(),
        modules: vec![ModuleInput {
            name: "main".to_string(),
            package_name: None,
            files: vec![("main.finch".to_string(), downstream_src.to_string())],
        }],
        external_modules: vec![config_ext],
        packed_modules: Vec::new(),
    };
    let out = check_package(&pkg, SemaConfig::default());
    assert!(
        !out.diagnostics.has_errors(),
        "expected downstream `.meta` consumer to compile cleanly, got: {:#?}",
        out.diagnostics.diagnostics()
    );
    let root = &out.package.modules[&out.package.root_module];
    let const_bool = |name: &str| {
        root.module_lets
            .iter()
            .find(|l| l.name == name)
            .and_then(|l| l.const_val.as_ref())
            .cloned()
    };
    assert_eq!(
        const_bool("sameLoopback"),
        Some(finch_sema::hir::ConstValue::Bool(true))
    );
    assert_eq!(
        const_bool("sameDefault"),
        Some(finch_sema::hir::ConstValue::Bool(true))
    );
    assert_eq!(
        const_bool("sameRetry"),
        Some(finch_sema::hir::ConstValue::Bool(true))
    );
    assert_eq!(
        const_bool("diffRetry"),
        Some(finch_sema::hir::ConstValue::Bool(false))
    );
    assert_eq!(
        const_bool("sameDict"),
        Some(finch_sema::hir::ConstValue::Bool(true))
    );
}

#[test]
fn reject_meta_import_handwritten_equality_in_const_and_bad_enum_label() {
    let custom_ext = compile_meta_external(
        "custom",
        r#"
pub struct Token: Debug {
    pub let raw: String
}

impl Equatable for Token {
    pub func equals(_ other: Token) -> Bool {
        return self.raw.lowercased() == other.raw.lowercased()
    }
}

pub enum Policy: Debug {
    case retry(attempts: Int = 3)
}

pub let guest = Token(raw: "guest")
"#,
    );

    // Reject 1: handwritten `Equatable` on `.meta`-imported type must be refused in constant `==`.
    let bad_const_eq = r#"
import custom

pub let same = custom.guest == custom.Token(raw: "GUEST")
"#;
    let pkg1 = PackageInput {
        package_name: "app".to_string(),
        root_module_name: "main".to_string(),
        modules: vec![ModuleInput {
            name: "main".to_string(),
            package_name: None,
            files: vec![("main.finch".to_string(), bad_const_eq.to_string())],
        }],
        external_modules: vec![custom_ext.clone()],
        packed_modules: Vec::new(),
    };
    let out1 = check_package(&pkg1, SemaConfig::default());
    assert!(out1.diagnostics.has_errors());
    assert!(
        out1.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("Token.equals")
                || d.notes.iter().any(|h| h.contains("Token.equals"))
                || d.labels.iter().any(|l| l
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("Token.equals")))),
        "expected handwritten `Token.equals` constant rejection, got: {:#?}",
        out1.diagnostics.diagnostics()
    );

    // Reject 2: wrong enum case label on `.meta`-imported enum must be refused with label diagnostic.
    let bad_enum_label = r#"
import custom

pub func make() -> custom.Policy {
    return custom.Policy.retry(wrong: 5)
}
"#;
    let pkg2 = PackageInput {
        package_name: "app".to_string(),
        root_module_name: "main".to_string(),
        modules: vec![ModuleInput {
            name: "main".to_string(),
            package_name: None,
            files: vec![("main.finch".to_string(), bad_enum_label.to_string())],
        }],
        external_modules: vec![custom_ext],
        packed_modules: Vec::new(),
    };
    let out2 = check_package(&pkg2, SemaConfig::default());
    assert!(out2.diagnostics.has_errors());
    assert!(
        out2.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0236") && !d.labels[0].span.is_dummy()),
        "expected E0236 non-dummy span for wrong `.meta` enum case label, got: {:#?}",
        out2.diagnostics.diagnostics()
    );
}
