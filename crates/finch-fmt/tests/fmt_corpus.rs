#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use finch_fmt::{FormatConfig, FormatError, format_file, format_source};

fn fmt_default(src: &str) -> String {
    let outcome = format_source("test.finch", src, &FormatConfig::default()).unwrap();
    let second = format_source("test.finch", &outcome.formatted, &FormatConfig::default()).unwrap();
    assert!(!second.changed, "formatter must be idempotent");
    assert!(second.unified_diff.is_none());
    assert_eq!(second.formatted, outcome.formatted);
    outcome.formatted
}

#[test]
fn formats_messy_spacing_and_indentation() {
    let messy = "func   add(  _   a :Int ,  b :  Int ) ->Int{\nlet   sum=a+b\n  let wrapped=a&+b&-1&*2\nreturn   sum+wrapped\n}\n";
    let expected = "\
func add(_ a: Int, b: Int) -> Int {
    let sum = a + b
    let wrapped = a &+ b &- 1 &* 2
    return sum + wrapped
}
";
    assert_eq!(fmt_default(messy), expected);
}

#[test]
fn test_imports_preserve_their_attribute() {
    let src = "import  time\n@Test    import  helpers.data\n@Test import json\n";
    assert_eq!(
        fmt_default(src),
        "import time\n@Test import helpers.data\n@Test import json\n"
    );
}

#[test]
fn tuple_projections_attach_subscripts_and_calls() {
    let src = "let item = split.0 [1]\nlet reply = callbacks.1 (item)\nlet empty: [Int] = []\n";
    let expected = "let item = split.0[1]\nlet reply = callbacks.1(item)\nlet empty: [Int] = []\n";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn tuple_conditions_look_like_tuple_statements() {
    let src = "func f() {\nif let( a,_ )=pair() ,let (b,( c , _ )):(Int,(Int,Int))=more(){ g() }\nwhile let(i ,x)=it.next(){ }\n}\n";
    let expected = "func f() {\n    if let (a, _) = pair(), let (b, (c, _)): (Int, (Int, Int)) = more() { g() }\n    while let (i, x) = it.next() {}\n}\n";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn formats_payload_defaults_and_constants_of_a_type() {
    let src = "enum Border{\ncase line( width:Int=1,String=\"a\" )\n}\nimpl Border{\npub static   let usual:Self=.line( )\n\n\n\nstatic let two=2\n}\n";
    let expected = "enum Border {\n    case line(width: Int = 1, String = \"a\")\n}\nimpl Border {\n    pub static let usual: Self = .line()\n\n    static let two = 2\n}\n";
    assert_eq!(fmt_default(src), expected);
    assert_eq!(fmt_default(expected), expected);
}

#[test]
fn separated_tuple_indices_cannot_be_merged_into_a_float() {
    let src = "\
let a = rows . 0 . 1
let b = rows.0.1
let c = matrix.0.1.0
let d = 0 . abs()
let e = [1. 2, 3]
let f = 1.2
";
    assert_eq!(
        fmt_default(src),
        "\
let a = rows.0 .1
let b = rows.0.1
let c = matrix.0.1.0
let d = 0.abs()
let e = [1 .2, 3]
let f = 1.2
"
    );
}

#[test]
fn contextual_actor_and_move_preserve_calls_and_argument_labels() {
    let src = "\
pub  actor queue < T >{
var actor:T
}
func run( actor :Job ){
send(move   actor,job:move   batch,move:move( actor ))
}
";
    let expected = "\
pub actor queue<T> {
    var actor: T
}
func run(actor: Job) {
    send(move actor, job: move batch, move: move(actor))
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn a_final_generic_field_can_end_at_the_closing_brace() {
    let src = "\
class Counter { let total: Atomic<Int> }
struct Nested { let value: Result<Int, Result<Int, Never>> }
class Names { let saved: alias<Int> }
func below(_ a: Int, _ b: Int) -> Bool { a < b }
";
    assert_eq!(fmt_default(src), src);
}

#[test]
fn distinguishes_generics_from_comparisons_and_nested_gtgt() {
    let src = "\
func twice< T : Scored & Send , U >( _ item : T ) -> Result< T , StartupError< U >> where T.Item == Int {
if a<b && c>d || x<=10 && y>=20 {
let ok = foo(a<b, c>d)
let shift = x>>2
let boxed = Mutex< [ String ] >( [] )
return .ok( item )
}
return .ok( item )
}
";
    let expected = "\
func twice<T: Scored & Send, U>(_ item: T) -> Result<T, StartupError<U>> where T.Item == Int {
    if a < b && c > d || x <= 10 && y >= 20 {
        let ok = foo(a < b, c > d)
        let shift = x >> 2
        let boxed = Mutex<[String]>([])
        return .ok(item)
    }
    return .ok(item)
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn formats_dict_optional_coalesce_and_ranges() {
    let src = "\
func demo( _ text : String , table : [ String : Int? ] ) -> String?? {
var empty : [ String : Int? ] = [ : ]
let slice = text.slice( utf8 : 0 ..< 1 )??\"fallback\"
let clamped = score.clamped( to : 0 ... 100 )
let neg = -15
let inverted = !text.isEmpty
let user = (fetchUser()?).name
let chained = user?.name
return .some( slice )
}
";
    let expected = "\
func demo(_ text: String, table: [String: Int?]) -> String?? {
    var empty: [String: Int?] = [:]
    let slice = text.slice(utf8: 0..<1) ?? \"fallback\"
    let clamped = score.clamped(to: 0...100)
    let neg = -15
    let inverted = !text.isEmpty
    let user = (fetchUser()?).name
    let chained = user?.name
    return .some(slice)
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn formats_a_set_like_an_array() {
    let src = "\
func demo() {
let a = # {1,2 , 3 , }
let b : Set<Int> = #{ }
let c = #{ [ 1 ],[ ] }
let d = f\"#{ a } {#{ 1 }.count}\"
let e = #{
1,
2
}
if #{1}.contains(1) { print(#{ \"x\" }) }
}
";
    let brackets = |text: &str| {
        let text = text.replace("# {1,2 , 3 , }", "[1,2 , 3 , ]");
        let text = text
            .replace("#{ }", "[ ]")
            .replace("#{\n1,\n2\n}", "[\n1,\n2\n]");
        text.replace("#{ [ 1 ],[ ] }", "[ [ 1 ],[ ] ]")
    };
    let formatted = fmt_default(src);
    assert_eq!(fmt_default(&formatted), formatted);
    for line in [
        "    let b: Set<Int> = #{}",
        "    let c = #{[1], []}",
        "    if #{1}.contains(1) { print(#{\"x\"}) }",
    ] {
        assert!(
            formatted.lines().any(|found| found == line),
            "{line}\n{formatted}"
        );
    }
    // The lines break where those of an array do.
    let array = fmt_default(&brackets(src));
    let lines = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| line.replace("#{", "[").replace('}', "]"))
            .collect()
    };
    assert_eq!(lines(&formatted), lines(&array));
}

#[test]
fn formats_par_let_scoped_on_exit_and_control_flow() {
    let src = "\
func run( _ x : Int ) -> Result< Int , Error > {
par let a = compute( x )?
par let b = compute( x + 1 )?
if a==0{
return .ok( 0 )
}else if a<0{
return .ok( -a )
}else{
let v = scoped{
return a+b
}onExit:{
cleanup()
}
return match v{
case 0=>.ok( 0 )
case _=>.ok( v )
}
}
}
";
    let expected = "\
func run(_ x: Int) -> Result<Int, Error> {
    par let a = compute(x)?
    par let b = compute(x + 1)?
    if a == 0 {
        return .ok(0)
    } else if a < 0 {
        return .ok(-a)
    } else {
        let v = scoped {
            return a + b
        } onExit: {
            cleanup()
        }
        return match v {
            case 0 => .ok(0)
            case _ => .ok(v)
        }
    }
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn formats_test_attributes_and_expect_macros() {
    let src = "\
@Test
func checks() {
let n=1_000_000
let hex=0xFF
let bin=0b1010_0101
let oct=0o77
#expect( !items.isEmpty && n==1_000_000 )
#expect( hex==255 && bin==165 && oct==63 )
}
";
    let expected = "\
@Test
func checks() {
    let n = 1_000_000
    let hex = 0xFF
    let bin = 0b1010_0101
    let oct = 0o77
    #expect(!items.isEmpty && n == 1_000_000)
    #expect(hex == 255 && bin == 165 && oct == 63)
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn preserves_cond_compile_branches_losslessly() {
    let src = "\
#if os(macOS)
func platformName() -> String {
return \"macOS\"
}
#elseif os(Linux) && arch(arm64)
func platformName() -> String {
return \"linux-arm64\"
}
#else
func platformName() -> String {
return \"other\"
}
#endif
";
    let expected = "\
#if os(macOS)
func platformName() -> String {
    return \"macOS\"
}
#elseif os(Linux) && arch(arm64)
func platformName() -> String {
    return \"linux-arm64\"
}
#else
func platformName() -> String {
    return \"other\"
}
#endif
";
    let formatted = fmt_default(src);
    assert_eq!(formatted, expected);
    // Verify inactive branches were NOT stripped!
    assert!(formatted.contains("\"macOS\""));
    assert!(formatted.contains("\"linux-arm64\""));
    assert!(formatted.contains("\"other\""));
    assert!(formatted.contains("#elseif os(Linux) && arch(arm64)"));
}

#[test]
fn preserves_cond_compile_inside_function_body() {
    let src = "\
func tag() -> String {
#if os(macOS)
let label=\"apple\"
return label
#else
let label=\"unix\"
return label
#endif
}
";
    let expected = "\
func tag() -> String {
    #if os(macOS)
    let label = \"apple\"
    return label
    #else
    let label = \"unix\"
    return label
    #endif
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn preserves_doc_line_and_nested_block_comments() {
    let src = "\
/// Computes the answer.   
/// Second doc line.
// Standalone line comment   
/* outer /* nested /* deep */ block */ comment */
func answer() -> Int {
let x = 42 // trailing comment   
let y = /* inline */ x + 1
return y
}
";
    let expected = "\
/// Computes the answer.
/// Second doc line.
// Standalone line comment
/* outer /* nested /* deep */ block */ comment */
func answer() -> Int {
    let x = 42 // trailing comment
    let y = /* inline */ x + 1
    return y
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn preserves_raw_multiline_and_interpolated_strings_byte_for_byte() {
    let src = "\
func strings() {
let raw = #\"\\d+\\.finch   \"#
let interp = f\"sum={a+b} nested={items.join(\" | \")}\"
let quoted = #\"Name: \"\\(label)\"\"#
let multi = \"\"\"
        indented line   
          more indented
        \"\"\"
}
";
    let expected = "\
func strings() {
    let raw = #\"\\d+\\.finch   \"#
    let interp = f\"sum={a+b} nested={items.join(\" | \")}\"
    let quoted = #\"Name: \"\\(label)\"\"#
    let multi = \"\"\"
        indented line   
          more indented
        \"\"\"
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn collapses_blank_lines_strips_trailing_spaces_and_normalizes_eof_newline() {
    let src = "\n\nfunc a() -> Int {   \n    return 1   \n}\n\n\n\nfunc b() -> Int {\n    return 2\n}\n\n\n";
    let expected = "\
func a() -> Int {
    return 1
}

func b() -> Int {
    return 2
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn handles_empty_and_whitespace_only_inputs() {
    let empty = format_source("empty.finch", "", &FormatConfig::default()).unwrap();
    assert_eq!(empty.formatted, "");
    assert!(!empty.changed);
    assert!(empty.unified_diff.is_none());

    let ws = format_source("ws.finch", "   \n\n  \t \n", &FormatConfig::default()).unwrap();
    assert_eq!(ws.formatted, "");
    assert!(ws.changed);
    assert!(ws.unified_diff.is_some());
}

#[test]
fn generates_standard_unified_diff_when_changed() {
    let src = "func main() {\nlet x=42\nprint(x)\n}\n";
    let outcome = format_source("src/main.finch", src, &FormatConfig::default()).unwrap();
    assert!(outcome.changed);
    let diff = outcome.unified_diff.expect("changed output must have diff");
    assert!(diff.starts_with("--- a/src/main.finch\n+++ b/src/main.finch\n@@ "));
    assert!(diff.contains("-let x=42\n"));
    assert!(diff.contains("+    let x = 42\n"));
}

#[test]
fn rejects_syntactically_broken_input_and_unclosed_cond_compile() {
    let broken_parse = "func broken( {\n    let x = \n";
    let err = format_source("broken.finch", broken_parse, &FormatConfig::default()).unwrap_err();
    assert!(matches!(err, FormatError::Syntax { .. }));
    assert!(!err.to_string().is_empty());

    let broken_lex = "func main() {\n    let s = \"unterminated\n}\n";
    let err = format_source("bad_str.finch", broken_lex, &FormatConfig::default()).unwrap_err();
    assert!(matches!(err, FormatError::Syntax { .. }));

    let unclosed_if = "#if os(macOS)\nfunc main() {}\n";
    let err = format_source("bad_if.finch", unclosed_if, &FormatConfig::default()).unwrap_err();
    assert!(matches!(err, FormatError::Syntax { .. }));
}

#[test]
fn format_file_respects_check_only_and_writes_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.finch");
    let messy = "func main() {\nlet x=42\n}\n";
    std::fs::write(&path, messy).unwrap();

    // check_only = true leaves file untouched
    let check_out = format_file(&path, true, &FormatConfig::default()).unwrap();
    assert!(check_out.changed);
    assert!(check_out.unified_diff.is_some());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), messy);

    // check_only = false writes formatted file back
    let write_out = format_file(&path, false, &FormatConfig::default()).unwrap();
    assert!(write_out.changed);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "func main() {\n    let x = 42\n}\n"
    );

    // Subsequent check reports unchanged
    let clean_out = format_file(&path, true, &FormatConfig::default()).unwrap();
    assert!(!clean_out.changed);
    assert!(clean_out.unified_diff.is_none());

    // Missing file returns FormatError::Io
    let missing = dir.path().join("does_not_exist.finch");
    let io_err = format_file(&missing, true, &FormatConfig::default()).unwrap_err();
    assert!(matches!(io_err, FormatError::Io { .. }));
    assert!(std::error::Error::source(&io_err).is_some());
}

fn collect_finch_files(root: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(root).unwrap();
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_finch_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("finch") {
            out.push(path);
        }
    }
}

#[test]
fn corpus_round_trip_and_idempotency_across_stdlib_and_examples() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().unwrap().parent().unwrap();

    let mut files = Vec::new();
    collect_finch_files(&repo_root.join("stdlib"), &mut files);
    collect_finch_files(&repo_root.join("examples"), &mut files);
    files.sort();

    assert!(
        files.len() >= 15,
        "expected full stdlib + examples corpus, found only {} files",
        files.len()
    );

    let config = FormatConfig::default();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let rel = path.strip_prefix(repo_root).unwrap().display().to_string();

        let first = format_source(&rel, &source, &config)
            .unwrap_or_else(|e| panic!("failed to format corpus file {rel}: {e}"));
        let second = format_source(&rel, &first.formatted, &config)
            .unwrap_or_else(|e| panic!("second pass failed for corpus file {rel}: {e}"));

        assert!(
            !second.changed,
            "corpus file {rel} was not idempotent:\n{}",
            second.unified_diff.unwrap_or_default()
        );
        assert_eq!(first.formatted, second.formatted);
    }
}

#[test]
fn formats_multiline_headers_where_clauses_chains_and_nested_delimiters() {
    let src = "\
func report(
    for id: Int,
    samples: [Int]
)
    -> Result<Int, Error> {
let edited = base
.inserting(2, at: 1)
.map { n in
n * 2
}
let nested = foo([
1,
2
])
return .ok(nested)
}

func sum<C: Iterable>(_ items: C) -> Int
where C.Iter.Item == Int {
var total = 0
for item in items {
total += item
}
return total
}
";
    let expected = "\
func report(
    for id: Int,
    samples: [Int]
)
    -> Result<Int, Error> {
    let edited = base
        .inserting(2, at: 1)
        .map { n in
            n * 2
        }
    let nested = foo([
        1,
        2
    ])
    return .ok(nested)
}

func sum<C: Iterable>(_ items: C) -> Int
    where C.Iter.Item == Int {
    var total = 0
    for item in items {
        total += item
    }
    return total
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn multiline_loop_and_condition_bodies_align_with_their_headers() {
    let input = "\
func check() {
for n in [1, 2,
3, 4] {
if matches(n,
2) {
print(n)
}
}
}
";
    let expected = "\
func check() {
    for n in [1, 2,
        3, 4] {
        if matches(n,
            2) {
            print(n)
        }
    }
}
";
    assert_eq!(fmt_default(input), expected);
}

#[test]
fn respects_custom_indent_width_and_handles_missing_eof_newline_diff() {
    let cfg = FormatConfig {
        indent_width: 2,
        max_width: 80,
    };
    let src = "func main() {\nlet x = 1\n}";
    let outcome = format_source("tiny.finch", src, &cfg).unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.formatted, "func main() {\n  let x = 1\n}\n");
    let diff = outcome.unified_diff.unwrap();
    assert!(diff.contains("--- a/tiny.finch\n+++ b/tiny.finch\n"));
    assert!(diff.contains("\\ No newline at end of file"));

    // Only missing EOF newline
    let no_nl = "func main() {\n    let x = 1\n}";
    let nl_outcome = format_source("nl.finch", no_nl, &FormatConfig::default()).unwrap();
    assert!(nl_outcome.changed);
    assert_eq!(nl_outcome.formatted, "func main() {\n    let x = 1\n}\n");
    let nl_diff = nl_outcome.unified_diff.unwrap();
    assert!(nl_diff.contains("\\ No newline at end of file"));
}

#[test]
fn preserves_raw_multiline_strings_and_multiline_block_comments() {
    let src = "\
/*
 * Multi-line header comment
 * /* nested inside */
 */
func rawMulti() -> String {
let s = #\"\"\"
        line with \\n literal
        line with \"quotes\"
        \"\"\"#
return s
}
";
    let expected = "\
/*
 * Multi-line header comment
 * /* nested inside */
 */
func rawMulti() -> String {
    let s = #\"\"\"
        line with \\n literal
        line with \"quotes\"
        \"\"\"#
    return s
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn preserves_split_header_cond_compile_and_prevents_token_merging() {
    let src = "\
#if os(macOS)
func platform() -> Result<Int, Box<Int> > {
#else
func platform() -> Result<Int, Box<Int> > {
#endif
return .ok(42)
}
";
    let expected = "\
#if os(macOS)
func platform() -> Result<Int, Box<Int> > {
#else
func platform() -> Result<Int, Box<Int> > {
#endif
    return .ok(42)
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn handles_crlf_line_endings_and_empty_braces_and_closures() {
    let src = "func f() {\r\nmatch x {\r\ncase .ok(_) => {}\r\ncase _ => { return }\r\n}\r\nlet ys = xs.map{ n in n*2 }\r\n}\r\n";
    let expected = "\
func f() {
    match x {
        case .ok(_) => {}
        case _ => { return }
    }
    let ys = xs.map { n in n * 2 }
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn formats_generic_impl_headers_without_extra_spaces() {
    let src = "\
impl < DB: sql.SqlExecutor > ManifestStore< DB > {
func open() -> Int {
return 1
}
}

impl < T > Box< T > {
func get() -> Int {
return 0
}
}

impl < K : Hashable , V : Into< Box< K > > > Map< K , V > {
func len() -> Int {
return 0
}
}

impl < K : Hashable , V : Into< Box< K >>> Map< K , V > {
func isEmpty() -> Bool {
return true
}
}
";
    let expected = "\
impl<DB: sql.SqlExecutor> ManifestStore<DB> {
    func open() -> Int {
        return 1
    }
}

impl<T> Box<T> {
    func get() -> Int {
        return 0
    }
}

impl<K: Hashable, V: Into<Box<K> > > Map<K, V> {
    func len() -> Int {
        return 0
    }
}

impl<K: Hashable, V: Into<Box<K>>> Map<K, V> {
    func isEmpty() -> Bool {
        return true
    }
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn expands_statement_single_line_if_else_and_preserves_short_expr_if_else() {
    let src = "\
func classify(_ item: Item, _ entry: Entry, _ a: Int, _ b: Int) -> Int {
    if item.isHtml { pagesSaved += 1 } else { assetsSaved += 1 }
    if a == 0 { zero() } else if a < 0 { neg() } else { pos() }
    if a > 0 { if b > 0 { both() } else { onlyA() } } else { neither() }
    if a > 0 { one() } else { two() } // trailing comment
    if a == 1 { return 1 }
    let tag = if entry.ok { \"OK \" } else { \"ERR\" }
    let veryLongTag = if entry.hasVeryLongBooleanPropertyName { \"first very long branch value\" } else { \"second very long branch value\" }
    print(tag)
    print(veryLongTag)
    return if a > b { a } else { b }
}
";
    let expected = "\
func classify(_ item: Item, _ entry: Entry, _ a: Int, _ b: Int) -> Int {
    if item.isHtml {
        pagesSaved += 1
    } else {
        assetsSaved += 1
    }
    if a == 0 {
        zero()
    } else if a < 0 {
        neg()
    } else {
        pos()
    }
    if a > 0 {
        if b > 0 {
            both()
        } else {
            onlyA()
        }
    } else {
        neither()
    }
    if a > 0 {
        one()
    } else {
        two()
    } // trailing comment
    if a == 1 { return 1 }
    let tag = if entry.ok { \"OK \" } else { \"ERR\" }
    let veryLongTag = if entry.hasVeryLongBooleanPropertyName {
        \"first very long branch value\"
    } else {
        \"second very long branch value\"
    }
    print(tag)
    print(veryLongTag)
    return if a > b { a } else { b }
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn breaks_and_aligns_long_fluent_dot_method_chains() {
    let src = "\
func build(_ item: Item, _ traceparent: String, _ raw: String) {
    let req = http.Request.get(item.url).withHeader(\"traceparent\", traceparent).withTimeout(time.Duration.seconds(10))
    let twoLong = http.Request.get(item.veryLongCanonicalEndpointUrlString).withHeader(\"Authorization\", \"Bearer some-very-long-token\")
    let shortProp = a.b.c.count
    let shortTwo = http.Url.parse(raw).ok()
    let shortThree = xs.a(1).b(2).c(3)
    let inString = \"a.foo(1).bar(2).baz(3).qux(4).quux(5).corge(6).grault(7).garply(8).waldo(9)\"
    let inArgs = wrap(a.firstLongCall(1).secondLongCall(2).thirdLongCall(3).fourthLongCall(4))
    let fromCall = makeBuilder(item.url).withHeader(\"X-Trace-Id\", traceparent).withTimeout(time.Duration.seconds(5))
    print(req)
    print(twoLong)
    print(shortProp)
    print(shortTwo)
    print(shortThree)
    print(inString)
    print(inArgs)
    print(fromCall)
}
";
    let expected = "\
func build(_ item: Item, _ traceparent: String, _ raw: String) {
    let req = http.Request.get(item.url)
        .withHeader(\"traceparent\", traceparent)
        .withTimeout(time.Duration.seconds(10))
    let twoLong = http.Request.get(item.veryLongCanonicalEndpointUrlString)
        .withHeader(\"Authorization\", \"Bearer some-very-long-token\")
    let shortProp = a.b.c.count
    let shortTwo = http.Url.parse(raw).ok()
    let shortThree = xs.a(1).b(2).c(3)
    let inString = \"a.foo(1).bar(2).baz(3).qux(4).quux(5).corge(6).grault(7).garply(8).waldo(9)\"
    let inArgs = wrap(a.firstLongCall(1).secondLongCall(2).thirdLongCall(3).fourthLongCall(4))
    let fromCall = makeBuilder(item.url)
        .withHeader(\"X-Trace-Id\", traceparent)
        .withTimeout(time.Duration.seconds(5))
    print(req)
    print(twoLong)
    print(shortProp)
    print(shortTwo)
    print(shortThree)
    print(inString)
    print(inArgs)
    print(fromCall)
}
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn f_strings_keep_source_labels_nested_quotes_and_sign_flags() {
    let literal = r##"f"{{{ value+1 = : 08,d}}} {f"{call("x")!r}"}""##;
    let source = format!("func   test(){{ print( {literal} ) }}");
    let formatted = fmt_default(&source);
    assert!(formatted.contains(literal), "{formatted}");
    let multiline = "f\"\"\"\n    line {name:👩🏽‍💻^{width}.3s}\n    \"\"\"";
    assert!(
        fmt_default(&format!("func test() {{\n    print({multiline})\n}}\n")).contains(multiline)
    );
}

#[test]
fn sendable_function_types_keep_their_parentheses() {
    let src = "struct Route {\nlet run:( (Int)->Int )&Send\nlet other: (((Int) -> Int)& Send)?\n}\ntypealias Work=(()->Void)&Send\n";
    let expected = "\
struct Route {
    let run: ((Int) -> Int) & Send
    let other: (((Int) -> Int) & Send)?
}
typealias Work = (() -> Void) & Send
";
    assert_eq!(fmt_default(src), expected);
}

#[test]
fn every_assignment_is_spaced_like_the_plain_one() {
    let operators = [
        "=", "+=", "-=", "*=", "/=", "%=", "&+=", "&-=", "&*=", "&=", "|=", "^=", "<<=", ">>=",
    ];
    for op in operators {
        assert_eq!(
            fmt_default(&format!("func f() {{\nx.y[0]{op}-z\nx  {op}\nz\n}}\n")),
            format!("func f() {{\n    x.y[0] {op} -z\n    x {op}\n        z\n}}\n")
        );
    }
}

#[test]
fn a_type_that_touches_an_equals_sign_gets_a_space() {
    let source = "func f(a: Int??= nil, b: Box<Int>= c) {\nlet x: Box<Box<Int>>= y\nlet z: Box<Box<Box<Int>>>=y\nx>>=2\n}\n";
    assert_eq!(
        fmt_default(source),
        "func f(a: Int?? = nil, b: Box<Int> = c) {\n    let x: Box<Box<Int>> = y\n    let z: Box<Box<Box<Int>>> = y\n    x >>= 2\n}\n"
    );
    let outcome = format_source("a.finch", source, &FormatConfig::default()).unwrap();
    assert!(outcome.changed && outcome.unified_diff.unwrap().contains("-x>>=2"));
}

/// Arguments inside brackets and parentheses close there, and the pair around
/// them stays a pair.
#[test]
fn generic_arguments_nest_in_every_kind_of_type() {
    let types = [
        "Result<[String: Set<Int>], E>",
        "Result<[Set<Int>], E>",
        "Box<(Int, Set<Int>)>",
        "Box<[Int: Box<Box<Int>>]>",
        "Box<Box<[Box<Int>]>>",
        "Box<([Set<Int>]) -> [Set<Int>]>",
        "Box<((Box<Int>) -> Box<Int>)?>",
        "Result<[String: [Box<Int>?]]?, E>?",
    ];
    for ty in types {
        let source = format!(
            "typealias Work = {ty}\n\nfunc f(a: {ty}, b: [{ty}]) -> {ty} {{\n    let n: {ty} = g()\n    return n\n}}\n"
        );
        assert_eq!(fmt_default(&source), source);
        let spaced = source.replace('<', " < ").replace(", ", " ,  ");
        assert_eq!(fmt_default(&spaced), source);
    }
}

#[test]
fn comparisons_beside_brackets_stay_comparisons() {
    let source = "\
func f(a: Int, b: Int) -> Bool {
    let x = a<b
    let y = [a<b, c>d]
    let z = MAX<items[b] && c>d
    let w = [MAX<b, c<MAX]
    return a < b && (a<b) == (b>a) && a>>b<c
}
";
    let expected = "\
func f(a: Int, b: Int) -> Bool {
    let x = a < b
    let y = [a < b, c > d]
    let z = MAX < items[b] && c > d
    let w = [MAX < b, c < MAX]
    return a < b && (a < b) == (b > a) && a >> b < c
}
";
    assert_eq!(fmt_default(source), expected);
    assert_eq!(fmt_default(expected), expected);
}
