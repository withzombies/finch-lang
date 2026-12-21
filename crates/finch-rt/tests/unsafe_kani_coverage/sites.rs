//! Find production unsafe operations, their safety contracts and their proof tags.
//! Record a byte offset immediately inside executable bodies for the optional
//! reachability audit. A trait implementation or extern declaration has no entry.

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::{spanned::Spanned, visit};

#[derive(Debug)]
pub(super) struct Site {
    pub line: usize,
    pub column: usize,
    pub kind: &'static str,
    pub entry: Option<usize>,
    pub safety: bool,
    pub proofs: Vec<String>,
}

struct Operation {
    span: Span,
    kind: &'static str,
    entry: Option<Span>,
    floor: usize,
}

#[derive(Default)]
struct Sites {
    operations: Vec<Operation>,
    floor: usize,
    literal_lines: BTreeSet<usize>,
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    use syn::{Meta, Token, punctuated::Punctuated};
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") {
            return true;
        }
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match attr.parse_args::<Meta>() {
            Ok(Meta::Path(p)) => p.is_ident("test"),
            Ok(Meta::List(list)) if list.path.is_ident("all") => list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .is_ok_and(|args| args.iter().any(|arg| arg.path().is_ident("test"))),
            _ => false,
        }
    })
}

impl Sites {
    fn record(&mut self, span: Span, kind: &'static str, entry: Option<Span>) {
        self.operations.push(Operation {
            span,
            kind,
            entry,
            floor: self.floor,
        });
        // A justification belongs to this operation alone. In particular
        // an unsafe function's contract cannot justify a block in its body.
        self.floor = span.start().line;
    }

    fn signature(&mut self, sig: &syn::Signature, body: Option<&syn::Block>) {
        if let syn::Safety::Unsafe(token) = &sig.safety {
            let entry = body
                .filter(|_| sig.constness.is_none())
                .map(|b| b.brace_token.span.open());
            self.record(token.span, "fn", entry);
        }
    }

    fn literal(&mut self, span: Span) {
        // A raw string can contain a line that looks like a standalone tag.
        self.literal_lines
            .extend(span.start().line..span.end().line);
    }

    /// In a macro, `unsafe(...)` marks an attribute and `unsafe fn(...)`
    /// denotes a pointer type. A definition has a name before the parameters.
    fn macro_unsafe(&mut self, span: Span, rest: impl Iterator<Item = TokenTree>) {
        let mut signature = false;
        let mut named = false;
        let mut external = false;
        for token in rest {
            match token {
                TokenTree::Ident(i) if i == "fn" => signature = true,
                TokenTree::Ident(i) if i == "extern" => external = true,
                TokenTree::Literal(_) => {} // ABI
                TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis && !named => return,
                TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => {
                    let body = Some(g.span_open());
                    if signature {
                        self.record(span, "macro-fn", body);
                    } else if external || named {
                        self.record(span, "macro-decl", None);
                    } else {
                        self.record(span, "macro-block", body);
                    }
                    return;
                }
                TokenTree::Punct(p) if p.as_char() == ';' => break,
                _ => named = true,
            }
        }
        self.record(span, "macro-decl", None);
    }

    fn macro_sites(&mut self, tokens: TokenStream) {
        let mut tokens = tokens.into_iter();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Group(g) => {
                    self.macro_sites(g.stream());
                    if g.delimiter() == Delimiter::Brace {
                        self.floor = g.span_close().end().line;
                    }
                }
                TokenTree::Ident(i) if i == "unsafe" => self.macro_unsafe(i.span(), tokens.clone()),
                TokenTree::Literal(lit) => self.literal(lit.span()),
                _ => {}
            }
        }
    }
}

impl<'ast> visit::Visit<'ast> for Sites {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::Item;
        let (attrs, qualifier, kind) = match item {
            Item::Fn(f) => (&f.attrs[..], None, "fn"),
            Item::Mod(m) => (&m.attrs[..], m.unsafety.as_ref(), "mod"),
            Item::Impl(i) => (&i.attrs[..], i.unsafety.as_ref(), "impl"),
            Item::Trait(t) => (&t.attrs[..], t.unsafety.as_ref(), "trait"),
            Item::ForeignMod(m) => (&m.attrs[..], m.unsafety.as_ref(), "extern"),
            Item::Macro(m) => (&m.attrs[..], None, "macro"),
            Item::Const(c) => (&c.attrs[..], None, "const"),
            Item::Static(s) => (&s.attrs[..], None, "static"),
            _ => (&[][..], None, ""),
        };
        if !test_only(attrs) {
            if let Some(token) = qualifier {
                self.record(token.span, kind, None);
            }
            if let Item::Fn(f) = item {
                self.signature(&f.sig, Some(&f.block));
            }
            visit::visit_item(self, item);
        }
        self.floor = item.span().end().line;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !matches!(item, syn::ImplItem::Fn(m) if test_only(&m.attrs)) {
            if let syn::ImplItem::Fn(f) = item {
                self.signature(&f.sig, Some(&f.block));
            }
            visit::visit_impl_item(self, item);
        }
        self.floor = item.span().end().line;
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if let syn::TraitItem::Fn(f) = item {
            self.signature(&f.sig, f.default.as_ref());
        }
        visit::visit_trait_item(self, item);
        self.floor = item.span().end().line;
    }

    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        if let syn::ForeignItem::Fn(f) = item {
            self.signature(&f.sig, None);
        }
        visit::visit_foreign_item(self, item);
        self.floor = item.span().end().line;
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let mut previous = block.brace_token.span.open().end().line;
        for stmt in &block.stmts {
            if matches!(stmt, syn::Stmt::Item(_)) {
                self.floor = previous;
            }
            self.visit_stmt(stmt);
            previous = stmt.span().end().line;
        }
    }

    fn visit_lit(&mut self, literal: &'ast syn::Lit) {
        self.literal(literal.span());
    }

    fn visit_expr_unsafe(&mut self, expr: &'ast syn::ExprUnsafe) {
        self.record(
            expr.unsafe_token.span,
            "block",
            Some(expr.block.brace_token.span.open()),
        );
        visit::visit_expr_unsafe(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.macro_sites(mac.tokens.clone());
    }
}

pub(super) fn tagged_sites(src: &str) -> Result<Vec<Site>, syn::Error> {
    use visit::Visit;
    let mut sites = Sites::default();
    let file = syn::parse_file(src)?;
    if !test_only(&file.attrs) {
        sites.visit_file(&file);
    }
    let lines: Vec<_> = src.lines().collect();
    let mut result = Vec::new();
    for op in sites.operations {
        let start = op.span.start();
        let end = start.line - 1;
        let floor = op.floor.max(end.saturating_sub(14));
        let notes = (floor..end)
            .rev()
            .filter(|line| !sites.literal_lines.contains(line))
            .map(|line| lines[line].trim())
            .take_while(|line| *line != "}");
        let proofs = notes
            .clone()
            .find_map(|line| line.strip_prefix("// KANI:"))
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut detail = false;
        let mut safety = false;
        for line in notes {
            if let Some(note) = line.strip_prefix("// SAFETY:") {
                safety = !note.trim().is_empty();
                break;
            }
            if let Some(doc) = line.strip_prefix("///") {
                let doc = doc.trim();
                if doc == "# Safety" {
                    safety = detail;
                    break;
                }
                detail |= !doc.is_empty();
            }
        }
        result.push(Site {
            line: start.line,
            column: start.column + 1,
            kind: op.kind,
            entry: op.entry.map(|s| s.byte_range().end),
            safety,
            proofs,
        });
    }
    Ok(result)
}

#[test]
fn sync_needs_a_tag_even_when_send_has_the_same_proof() {
    let src = r#"
        // KANI: proof_owner
        unsafe impl Send for Task {}
        unsafe impl Sync for Task {}
    "#;
    assert_eq!(tags(src), ["proof_owner", ""]);
}

#[test]
fn adjacent_functions_and_methods_cannot_reuse_tags() {
    let src = r#"
        // KANI: proof_first
        unsafe fn first() {}
        unsafe fn second() {}
        impl Owner {
            // KANI: proof_method
            unsafe fn call() {}
            fn next() { unsafe { other() } }
        }
        fn outer() {
            // KANI: proof_outer
            unsafe { setup() };
            unsafe fn nested() {}
        }
    "#;
    assert_eq!(
        tags(src),
        ["proof_first", "", "proof_method", "", "proof_outer", ""]
    );
}

#[test]
fn pointer_types_and_literals_never_count_as_operations_or_tags() {
    let src = r##"
        // KANI: proof_pointer
        pub type Callback =
            unsafe extern "C" fn(x: i32);
        #[unsafe(no_mangle)] pub unsafe extern "C" fn untagged(callback: Callback) {}
        fn run() {
            let text = r#"
                unsafe { nothing() }
                // KANI: proof_inside_a_literal
            "#;
            let nested = "text // KANI: proof_in_text";
            unsafe { actual() };
        }
    "##;
    assert_eq!(tags(src), ["", ""]);
}

#[test]
fn macro_templates_and_calls_keep_their_own_operations() {
    let src = r#"
        macro_rules! emit {
            ($name:ident) => {
                #[unsafe(no_mangle)]
                // KANI: proof_export
                pub unsafe extern "C" fn $name(callback: unsafe extern "C" fn()) {
                    // KANI: proof_inner
                    unsafe { actual() };
                }
            };
        }
        fn nested() {
            // KANI: proof_in_call
            assert!(unsafe { read() });
        }
    "#;
    assert_eq!(tags(src), ["proof_export", "proof_inner", "proof_in_call"]);
}

#[test]
fn only_unconditionally_test_code_is_exempt() {
    let src = r#"
        #[cfg(all(not(miri), test))]
        mod tests { fn helper() { let _ = "{"; unsafe { hidden() } } }
        #[test]
        fn check() { unsafe { hidden() } }
        #[cfg(any(test, feature = "live"))]
        mod production { unsafe impl Send for Shared {} }
        #[cfg(not(test))]
        unsafe extern "C" { fn sysconf(v: i32); }
    "#;
    assert_eq!(tags(src), ["", ""]);
}

fn tags(src: &str) -> Vec<String> {
    tagged_sites(src)
        .unwrap()
        .into_iter()
        .map(|site| site.proofs.join(","))
        .collect()
}

#[test]
fn a_safety_contract_and_a_proof_reference_are_separate_obligations() {
    let src = r#"
        /// # Safety
        /// The pointer must be live on entry.
        // KANI: proof_enter
        unsafe fn transfer() {
            // SAFETY: The caller owns the buffer.
            unsafe { first() };
            // KANI: proof_last
            unsafe { last() };
            // SAFETY:
            // KANI: proof_blank
            unsafe { empty() };
        }
    "#;
    let sites = tagged_sites(src).unwrap();
    assert_eq!(
        sites.iter().map(|s| s.safety).collect::<Vec<_>>(),
        [true, true, false, false]
    );
    assert_eq!(tags(src), ["proof_enter", "", "proof_last", "proof_blank"]);
}

#[test]
fn probes_target_body_entries_even_after_unicode_and_multiline_signatures() {
    let src = r#"
        unsafe impl Send for View {}
        unsafe extern "C" { fn dispatch(); }
        // 🐦
        unsafe fn next(
            current: Option<unsafe extern "C" fn()>
        ) { enter(); let _ = unsafe { load() }; }
        macro_rules! read {
            ($name:ident) => { unsafe fn $name() { run(unsafe { fetch() }) } };
        }
    "#;
    let sites = tagged_sites(src).unwrap();
    let after: Vec<_> = sites
        .iter()
        .map(|s| s.entry.map(|n| src[n..].split_whitespace().next().unwrap()))
        .collect();
    assert_eq!(
        after,
        [
            None,
            None,
            Some("enter();"),
            Some("load()"),
            Some("run(unsafe"),
            Some("fetch()")
        ]
    );
}
