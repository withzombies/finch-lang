//! Find runtime operations and their nearby proof references.
use std::collections::BTreeSet;
use syn::{spanned::Spanned, visit};

/// Only operations in the same item may share a nearby proof tag.
#[derive(Default)]
struct Sites {
    // Zero-based line offsets into the source, with an exclusive end.
    ranges: Vec<std::ops::Range<usize>>,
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

/// In a macro, `unsafe(...)` marks an attribute and `unsafe fn(...)`
/// denotes a pointer type. A function definition has a name before `(`.
fn macro_operation(tail: impl Iterator<Item = proc_macro2::TokenTree>) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    for token in tail {
        match token {
            TokenTree::Ident(word) if word == "extern" || word == "fn" => {}
            TokenTree::Literal(_) => {} // ABI name
            TokenTree::Group(g) => return g.delimiter() != Delimiter::Parenthesis,
            _ => return true,
        }
    }
    true
}

impl Sites {
    fn record(&mut self, span: proc_macro2::Span) {
        let line = span.start().line - 1;
        self.ranges
            .push(self.floor.max(line.saturating_sub(14)).min(line)..line);
    }

    fn literal(&mut self, span: proc_macro2::Span) {
        // A raw string can contain a line that looks like a standalone tag.
        self.literal_lines
            .extend(span.start().line..span.end().line);
    }

    /// Macro definitions and invocations contain token trees, so syn cannot
    /// walk them as regular Rust items. Keep their unsafe operations visible.
    fn macro_sites(&mut self, tokens: proc_macro2::TokenStream) {
        use proc_macro2::{Delimiter, TokenTree};
        let mut tokens = tokens.into_iter();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Group(group) => {
                    self.macro_sites(group.stream());
                    if group.delimiter() == Delimiter::Brace {
                        self.floor = group.span_close().end().line;
                    }
                }
                TokenTree::Ident(ident) if ident == "unsafe" && macro_operation(tokens.clone()) => {
                    self.record(ident.span());
                }
                TokenTree::Literal(literal) => self.literal(literal.span()),
                _ => {}
            }
        }
    }
}

impl<'ast> visit::Visit<'ast> for Sites {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::Item;
        let (attrs, qualifier) = match item {
            Item::Fn(f) => (&f.attrs[..], None),
            Item::Mod(m) => (&m.attrs[..], m.unsafety.as_ref()),
            Item::Impl(i) => (&i.attrs[..], i.unsafety.as_ref()),
            Item::Trait(t) => (&t.attrs[..], t.unsafety.as_ref()),
            Item::ForeignMod(m) => (&m.attrs[..], m.unsafety.as_ref()),
            Item::Macro(m) => (&m.attrs[..], None),
            _ => (&[][..], None),
        };
        if !test_only(attrs) {
            if let Some(token) = qualifier {
                self.record(token.span);
            }
            visit::visit_item(self, item);
        }
        self.floor = item.span().end().line;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !matches!(item, syn::ImplItem::Fn(m) if test_only(&m.attrs)) {
            visit::visit_impl_item(self, item);
        }
        self.floor = item.span().end().line;
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        visit::visit_trait_item(self, item);
        self.floor = item.span().end().line;
    }

    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        visit::visit_foreign_item(self, item);
        self.floor = item.span().end().line;
    }

    fn visit_signature(&mut self, sig: &'ast syn::Signature) {
        if let syn::Safety::Unsafe(token) = &sig.safety {
            self.record(token.span);
        }
        visit::visit_signature(self, sig);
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
        self.record(expr.unsafe_token.span);
        visit::visit_expr_unsafe(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.macro_sites(mac.tokens.clone());
    }
}

pub(super) fn tagged_sites(src: &str) -> Result<Vec<(usize, Vec<String>)>, syn::Error> {
    use visit::Visit;
    let mut sites = Sites::default();
    sites.visit_file(&syn::parse_file(src)?);
    let lines: Vec<_> = src.lines().collect();
    Ok(sites
        .ranges
        .into_iter()
        .map(|range| {
            let idx = range.end;
            let tags = range
                .rev()
                .filter(|line| !sites.literal_lines.contains(line))
                .map(|line| lines[line].trim())
                .take_while(|line| *line != "}")
                .find_map(|line| line.strip_prefix("// KANI:"))
                .unwrap_or_default()
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|part| part.starts_with("proof_"))
                .map(str::to_owned)
                .collect();
            (idx, tags)
        })
        .collect())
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
        .map(|(_, tags)| tags.join(","))
        .collect()
}
