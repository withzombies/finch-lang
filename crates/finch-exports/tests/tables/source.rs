//! Finds the exported functions in the source of the runtime, for one target.
//!
//! It follows the `mod` items and evaluates `cfg`, so tests and proofs do not
//! count. An export that it cannot read in full is an error.

use proc_macro2::{Span, TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use syn::parse::{ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{Attribute, Ident, Item, Meta, Token, Type};

#[derive(Debug, Clone, Copy)]
pub struct Target {
    os: &'static str,
    arch: &'static str,
}

impl Target {
    pub const fn new(os: &'static str, arch: &'static str) -> Self {
        Self { os, arch }
    }

    /// Whether a shipped runtime for this target contains an item.
    fn has(self, attrs: &[Attribute]) -> Result<bool, String> {
        for attr in attrs.iter().filter(|attr| attr.path().is_ident("cfg")) {
            let meta = attr.parse_args::<Meta>().map_err(text)?;
            if !self.is(&meta)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn is(self, meta: &Meta) -> Result<bool, String> {
        let name = meta.path().get_ident().map(Ident::to_string);
        let name = name.unwrap_or_default();
        match meta {
            Meta::Path(_) => match name.as_str() {
                "test" | "kani" | "miri" | "finch_sanitize" => Ok(false),
                "unix" => Ok(true),
                _ => Err(format!("unknown cfg `{name}`")),
            },
            Meta::NameValue(pair) => {
                let syn::Expr::Lit(value) = &pair.value else {
                    return Err(format!("the value of cfg `{name}` is no literal"));
                };
                let syn::Lit::Str(value) = &value.lit else {
                    return Err(format!("the value of cfg `{name}` is no text"));
                };
                match (name.as_str(), value.value().as_str()) {
                    ("target_os", os) => Ok(os == self.os),
                    ("target_arch", arch) => Ok(arch == self.arch),
                    ("target_vendor", vendor) => Ok((vendor == "apple") == (self.os == "macos")),
                    ("feature", "batteries") => Ok(true),
                    ("feature", "kani-check" | "telemetry" | "test-epoll")
                    | ("finch_sanitize", _) => Ok(false),
                    (_, value) => Err(format!("unknown cfg `{name} = \"{value}\"`")),
                }
            }
            Meta::List(list) => {
                let parts = list
                    .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                    .map_err(text)?;
                let parts = parts.iter().map(|part| self.is(part));
                let parts = parts.collect::<Result<Vec<_>, _>>()?;
                match (name.as_str(), &parts[..]) {
                    ("all", parts) => Ok(parts.iter().all(|part| *part)),
                    ("any", parts) => Ok(parts.iter().any(|part| *part)),
                    ("not", [part]) => Ok(!part),
                    _ => Err(format!("unknown cfg `{name}(...)`")),
                }
            }
        }
    }
}

/// What a function says about one argument.
pub enum Argument {
    /// A parameter of an ordinary function.
    Type(Box<Type>),
    /// A parameter of `buffer_export!`, such as `text`.
    Kind(Ident),
}

/// One exported function.
pub struct Export {
    pub name: String,
    /// The name for the linker, if it is another one.
    pub linked_as: Option<&'static str>,
    /// Where other crates find it, such as `finch_rt::sync::rt_mutex_lock`.
    pub path: String,
    pub arguments: Vec<(String, Argument)>,
    /// The output slots, in groups if the result is a tuple of tuples.
    pub slots: Vec<Vec<(String, Type)>>,
    pub result: Option<Type>,
    /// The attribute `runtime` or `builtin` and what it contains.
    pub facts: Option<(String, Vec<Fact>)>,
    place: String,
}

impl Export {
    /// An error that names this function and its line.
    pub fn error(&self, what: impl std::fmt::Display) -> String {
        format!("{}: `{}`: {what}", self.place, self.name)
    }
}

/// `"fs"`, `parks` or `takes(0)`.
pub enum Fact {
    Module(String),
    Word(String, Vec<String>),
}

/// What a name in a signature stands for.
enum Alias {
    Type(Box<Type>),
    /// An enum with a representation, such as `u8`.
    Enum(String),
}

pub struct Source {
    target: Target,
    pub exports: BTreeMap<String, Export>,
    aliases: BTreeMap<String, Vec<(PathBuf, Alias)>>,
    /// The structs that start with the header of a counted object.
    objects: BTreeSet<String>,
    /// Functions of the runtime that this source declares to call them.
    pub imports: Vec<Export>,
}

/// A module that the walk is in.
struct Module<'a> {
    file: &'a Path,
    /// Where the files of its modules are.
    children: PathBuf,
    /// The modules on the way from the root that other crates can name.
    path: String,
}

impl Source {
    /// `crates` is the directory with the crates of the workspace.
    pub fn read(crates: &Path, target: Target) -> Result<Self, String> {
        let mut source = Self::empty(target);
        for (name, exports) in [("finch-abi", false), ("finch-rt", true)] {
            let root = crates.join(name).join("src/lib.rs");
            let path = name.replace('-', "_");
            source.file(&root, &crates.join(name).join("src"), &path)?;
            if !exports && !source.exports.is_empty() {
                return Err(format!("{name} exports a function"));
            }
        }
        Ok(source)
    }

    /// A crate that calls the runtime by its C names. Its names of types are
    /// its own.
    pub fn read_caller(crates: &Path, name: &str, target: Target) -> Result<Self, String> {
        let mut source = Self::empty(target);
        let src = crates.join(name).join("src");
        source.file(&src.join("lib.rs"), &src, &name.replace('-', "_"))?;
        Ok(source)
    }

    /// A runtime of one file, for the tests of the generator.
    pub fn of(text: &str, target: Target) -> Result<Self, String> {
        let mut source = Self::empty(target);
        let module = Module {
            file: Path::new("lib.rs"),
            children: PathBuf::new(),
            path: "finch_rt".into(),
        };
        source.items(&module, &syn::parse_file(text).map_err(self::text)?.items)?;
        Ok(source)
    }

    fn empty(target: Target) -> Self {
        Self {
            target,
            exports: BTreeMap::new(),
            aliases: BTreeMap::new(),
            objects: BTreeSet::new(),
            imports: Vec::new(),
        }
    }

    fn file(&mut self, file: &Path, children: &Path, path: &str) -> Result<(), String> {
        let named = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
        let text = fs::read_to_string(file).map_err(|e| named(&e))?;
        let parsed = syn::parse_file(&text).map_err(|e| named(&e))?;
        let module = Module {
            file,
            children: children.to_owned(),
            path: path.to_owned(),
        };
        self.items(&module, &parsed.items)
    }

    fn items(&mut self, module: &Module<'_>, items: &[Item]) -> Result<(), String> {
        items.iter().try_for_each(|item| self.item(module, item))
    }

    fn item(&mut self, module: &Module<'_>, item: &Item) -> Result<(), String> {
        let at = |span: Span| format!("{}:{}", module.file.display(), span.start().line);
        let attrs = match item {
            Item::Const(i) => &i.attrs,
            Item::Enum(i) => &i.attrs,
            Item::Fn(i) => &i.attrs,
            Item::ForeignMod(i) => &i.attrs,
            Item::Impl(i) => &i.attrs,
            Item::Macro(i) => &i.attrs,
            Item::Mod(i) => &i.attrs,
            Item::Struct(i) => &i.attrs,
            Item::Trait(i) => &i.attrs,
            Item::Type(i) => &i.attrs,
            // Nothing in the others is a function with a body. An exported
            // static is no function either.
            _ => return Ok(()),
        };
        let place = |e| format!("{}: {e}", at(item.span()));
        if !self.target.has(attrs).map_err(place)? {
            return Ok(());
        }
        let mut allowed = 0;
        match item {
            Item::Mod(inner) => return self.module(module, inner),
            Item::Type(alias) => {
                let meaning = Alias::Type(alias.ty.clone());
                self.alias(module, &alias.ident, meaning);
            }
            Item::Enum(item) => {
                for attr in item.attrs.iter().filter(|a| a.path().is_ident("repr")) {
                    let size = attr.parse_args::<Ident>().map_err(|e| place(text(e)))?;
                    self.alias(module, &item.ident, Alias::Enum(size.to_string()));
                }
            }
            Item::Struct(item) => {
                let first = item.fields.iter().next().map(|field| &field.ty);
                if matches!(first, Some(Type::Path(path)) if path.path.is_ident("ObjHeader")) {
                    self.objects.insert(item.ident.to_string());
                }
            }
            Item::Fn(function) => {
                let place = at(function.sig.ident.span());
                let facts = facts(attrs).map_err(|e| format!("{place}: {e}"))?;
                let name = function.sig.ident.to_string();
                if attrs.iter().any(is_export) {
                    allowed = 1;
                    let export = plain(function, module, facts, place);
                    self.export(export.map_err(|e| format!("`{name}`: {e}"))?)?;
                } else if facts.is_some() {
                    return Err(format!("{place}: `{name}` is not exported"));
                }
            }
            // The macro itself. Its uses have the names of the functions.
            Item::Macro(i) if i.ident.as_ref().is_some_and(|i| i == "buffer_export") => {
                return Ok(());
            }
            Item::Macro(i) if i.mac.path.segments.last().is_some_and(is_buffer_export) => {
                let read = |input: ParseStream<'_>| buffer(input, module, &at);
                let export = read.parse2(i.mac.tokens.clone());
                return self.export(export.map_err(|e| format!("{}: {e}", at(e.span())))?);
            }
            _ => {}
        }
        // An export that no arm above has seen would be missing in the table.
        let mut found = Mentions::default();
        found.visit_item(item);
        for import in found.imports {
            let place = at(import.sig.ident.span());
            let import = self::import(&import, module, place.clone());
            self.imports
                .extend(import.map_err(|e| format!("{place}: {e}"))?);
        }
        match found.names.get(allowed) {
            Some(span) => Err(format!("{}: write the export out", at(*span))),
            None => Ok(()),
        }
    }

    fn module(&mut self, module: &Module<'_>, inner: &syn::ItemMod) -> Result<(), String> {
        let name = inner.ident.to_string();
        // Others name a function of a private module through a `pub use`.
        let path = match inner.vis {
            syn::Visibility::Public(_) => format!("{}::{name}", module.path),
            _ => module.path.clone(),
        };
        if let Some((_, items)) = &inner.content {
            let inner = Module {
                file: module.file,
                children: module.children.join(&name),
                path,
            };
            return self.items(&inner, items);
        }
        let named = inner.attrs.iter().find(|a| a.path().is_ident("path"));
        if let Some(attr) = named {
            let Meta::NameValue(pair) = &attr.meta else {
                return Err(format!("the path of module `{name}` is no text"));
            };
            let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(file),
                ..
            }) = &pair.value
            else {
                return Err(format!("the path of module `{name}` is no text"));
            };
            let beside = module.file.parent().unwrap_or(Path::new(""));
            let file = beside.join(file.value());
            let children = file.parent().unwrap_or(Path::new("")).to_owned();
            return self.file(&file, &children, &path);
        }
        let children = module.children.join(&name);
        let file = children.join("mod.rs");
        if file.exists() {
            return self.file(&file, &children, &path);
        }
        self.file(&children.with_extension("rs"), &children, &path)
    }

    fn alias(&mut self, module: &Module<'_>, name: &Ident, meaning: Alias) {
        let known = self.aliases.entry(name.to_string()).or_default();
        known.push((module.file.to_owned(), meaning));
    }

    fn export(&mut self, export: Export) -> Result<(), String> {
        if !export.name.starts_with("rt_") {
            return Err(export.error("the name has to start with `rt_`"));
        }
        if let Some(old) = self.exports.get(&export.name) {
            return Err(old.error(format!("exported twice, also at {}", export.place)));
        }
        self.exports.insert(export.name.clone(), export);
        Ok(())
    }

    /// The C type of one argument or result, in the words of `symbols.rs`.
    pub fn scalar(&self, ty: &Type) -> Result<String, String> {
        let one_value = || "this type is not one C value".to_owned();
        match ty {
            Type::Ptr(pointer) => self.address(&pointer.elem),
            Type::Reference(reference) => self.address(&reference.elem),
            Type::FnPtr(function) => Ok(format!("Code({})", function.inputs.len())),
            Type::Paren(inner) => self.scalar(&inner.elem),
            Type::Group(inner) => self.scalar(&inner.elem),
            Type::Path(path) => {
                let last = path.path.segments.last().ok_or_else(one_value)?;
                if last.ident == "Option"
                    && let syn::PathArguments::AngleBracketed(arguments) = &last.arguments
                    && let Some(syn::GenericArgument::Type(inner)) = arguments.args.first()
                    && let Ok(code) = self.scalar(inner)
                    && code.starts_with("Code(")
                {
                    return Ok(code);
                }
                self.named(&last.ident.to_string())
            }
            _ => Err(one_value()),
        }
    }

    /// A pointer to a slice, to text or to a trait object is two words. What
    /// another one points to says whether it is a counted object, memory for
    /// one value or an address that C knows nothing about.
    pub fn address(&self, target: &Type) -> Result<String, String> {
        let name = match target {
            Type::Slice(_) | Type::TraitObject(_) => Some("str".into()),
            Type::Path(path) => path.path.segments.last().map(|last| last.ident.to_string()),
            _ => None,
        };
        let name = name.unwrap_or_default();
        Ok(match name.as_str() {
            "str" => return Err("this pointer is not one C value".into()),
            "BufferHeader" => "Buffer".into(),
            "ElemOps" => "Elems".into(),
            "SetOps" => "Members".into(),
            "DictOps" => "Entries".into(),
            // A byte is how these functions name memory of any type.
            "u8" => "Ptr".into(),
            _ if self.is_object(&name) => "Object".into(),
            _ => match self.scalar(target) {
                Ok(value) if value != "Ptr" && !value.starts_with("Code(") => {
                    format!("Slot(&{value})")
                }
                _ => "Ptr".into(),
            },
        })
    }

    /// Whether this is a struct that starts with the header of a counted
    /// object, or another name of one.
    fn is_object(&self, name: &str) -> bool {
        let meaning = |(_, alias): &(PathBuf, Alias)| {
            let Alias::Type(ty) = alias else {
                return false;
            };
            let Type::Path(path) = &**ty else {
                return false;
            };
            let last = path.path.segments.last();
            last.is_some_and(|last| self.is_object(&last.ident.to_string()))
        };
        let aliases = self.aliases.get(name);
        name == "ObjHeader"
            || self.objects.contains(name)
            || aliases.is_some_and(|aliases| aliases.iter().all(meaning))
    }

    fn named(&self, name: &str) -> Result<String, String> {
        match name {
            "i64" | "u64" | "isize" | "usize" => return Ok("I64".into()),
            "i32" | "u32" => return Ok("I32".into()),
            "u8" => return Ok("I8".into()),
            "bool" => return Ok("Bool".into()),
            "f64" => return Ok("F64".into()),
            _ => {}
        }
        let mut meaning = None;
        for (_, alias) in self.aliases.get(name).into_iter().flatten() {
            let found = match alias {
                Alias::Type(ty) => self.scalar(ty)?,
                Alias::Enum(size) => self.named(size)?,
            };
            if meaning.is_some_and(|old| old != found) {
                return Err(format!("`{name}` has two meanings in C"));
            }
            meaning = Some(found);
        }
        meaning.ok_or_else(|| format!("there is no type `{name}` that is one C value"))
    }
}

fn text(error: syn::Error) -> String {
    error.to_string()
}

fn is_buffer_export(segment: &syn::PathSegment) -> bool {
    segment.ident == "buffer_export"
}

/// `#[unsafe(no_mangle)]` or `#[unsafe(export_name = ...)]`.
fn is_export(attr: &Attribute) -> bool {
    matches!(&attr.meta, Meta::List(list) if list.path.is_ident("unsafe"))
        && !mentions(attr).is_empty()
}

fn mentions(attr: &Attribute) -> Vec<Span> {
    let mut found = Mentions::default();
    found.visit_attribute(attr);
    found.names
}

/// Every place that gives something a name for the linker, and every foreign
/// function, also inside a function.
#[derive(Default)]
struct Mentions {
    names: Vec<Span>,
    imports: Vec<syn::ForeignItemFn>,
}

impl Mentions {
    fn tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Ident(word)
                    if word == "no_mangle" || word == "export_name" || word == "buffer_export" =>
                {
                    self.names.push(word.span());
                }
                _ => {}
            }
        }
    }
}

impl Visit<'_> for Mentions {
    fn visit_attribute(&mut self, attr: &Attribute) {
        match &attr.meta {
            Meta::List(list) => self.tokens(list.tokens.clone()),
            meta if meta.path().is_ident("no_mangle") || meta.path().is_ident("export_name") => {
                self.names.push(meta.span());
            }
            _ => {}
        }
    }

    fn visit_foreign_item_fn(&mut self, import: &syn::ForeignItemFn) {
        self.imports.push(import.clone());
    }

    fn visit_macro(&mut self, mac: &syn::Macro) {
        if mac.path.segments.last().is_some_and(is_buffer_export) {
            self.names.push(mac.path.span());
        }
        self.tokens(mac.tokens.clone());
    }
}

/// The declaration of a runtime function. Other foreign functions belong to
/// the system or to a C library.
fn import(
    import: &syn::ForeignItemFn,
    module: &Module<'_>,
    place: String,
) -> Result<Option<Export>, String> {
    let mut name = import.sig.ident.to_string();
    if let Some(attr) = import.attrs.iter().find(|a| a.path().is_ident("link_name")) {
        let Meta::NameValue(pair) = &attr.meta else {
            return Err(format!("the linker's name of `{name}` is no text"));
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(linked),
            ..
        }) = &pair.value
        else {
            return Err(format!("the linker's name of `{name}` is no text"));
        };
        name = linked.value();
    }
    if !name.starts_with("rt_") {
        return Ok(None);
    }
    signature(name, &import.sig, module, None, place).map(Some)
}

/// The attribute `runtime` or `builtin` of a function.
fn facts(attrs: &[Attribute]) -> Result<Option<(String, Vec<Fact>)>, String> {
    let mut facts = None;
    for attr in attrs {
        let ours = ["runtime", "builtin"];
        let Some(word) = ours.into_iter().find(|word| attr.path().is_ident(word)) else {
            continue;
        };
        if facts.is_some() {
            return Err("two attributes describe one function".into());
        }
        let list = attr.parse_args_with(Punctuated::<Fact, Token![,]>::parse_terminated);
        facts = Some((word.to_owned(), list.map_err(text)?.into_iter().collect()));
    }
    Ok(facts)
}

impl syn::parse::Parse for Fact {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(syn::LitStr) {
            return Ok(Self::Module(input.parse::<syn::LitStr>()?.value()));
        }
        let word = input.parse::<Ident>()?.to_string();
        let mut values = Vec::new();
        if input.peek(syn::token::Paren) {
            let inner;
            syn::parenthesized!(inner in input);
            let list = Punctuated::<TokenTree, Token![,]>::parse_terminated(&inner)?;
            values = list.iter().map(TokenTree::to_string).collect();
        }
        Ok(Self::Word(word, values))
    }
}

/// An exported function without a macro.
fn plain(
    function: &syn::ItemFn,
    module: &Module<'_>,
    facts: Option<(String, Vec<Fact>)>,
    place: String,
) -> Result<Export, String> {
    let name = function.sig.ident.to_string();
    Ok(Export {
        linked_as: linked_as(&function.attrs)?,
        ..signature(name, &function.sig, module, facts, place)?
    })
}

fn signature(
    name: String,
    signature: &syn::Signature,
    module: &Module<'_>,
    facts: Option<(String, Vec<Fact>)>,
    place: String,
) -> Result<Export, String> {
    let mut arguments = Vec::new();
    for input in &signature.inputs {
        let syn::FnArg::Typed(input) = input else {
            return Err("an exported function has no receiver".into());
        };
        let syn::Pat::Ident(argument) = &*input.pat else {
            return Err("an argument of an exported function needs a name".into());
        };
        let ty = Argument::Type(input.ty.clone());
        arguments.push((argument.ident.to_string(), ty));
    }
    Ok(Export {
        linked_as: None,
        path: format!("{}::{name}", module.path),
        name,
        arguments,
        slots: Vec::new(),
        result: match &signature.output {
            syn::ReturnType::Default => None,
            syn::ReturnType::Type(_, ty) => result(ty),
        },
        facts,
        place,
    })
}

/// The entry point carries the version of the ABI in its name.
fn linked_as(attrs: &[Attribute]) -> Result<Option<&'static str>, String> {
    let given = attrs.iter().find_map(|attr| match &attr.meta {
        Meta::List(list) if is_export(attr) => Some(list.tokens.to_string().replace(' ', "")),
        _ => None,
    });
    match given.as_deref() {
        Some("export_name=finch_abi::runtime_abi!(entry)") => Ok(Some("runtime_abi!(entry)")),
        Some("no_mangle") => Ok(None),
        other => Err(format!("unknown name for the linker: {other:?}")),
    }
}

/// `()` and `!` are no value in C.
fn result(ty: &Type) -> Option<Type> {
    match ty {
        Type::Never(_) => None,
        Type::Tuple(tuple) if tuple.elems.is_empty() => None,
        ty => Some(ty.clone()),
    }
}

/// `a: i64, b: NewBytes` in the output slots of `buffer_export!`.
fn slots_of_one_tuple(input: ParseStream<'_>) -> syn::Result<Vec<(String, Type)>> {
    let slot = |input: ParseStream<'_>| {
        let name = input.parse::<Ident>()?.to_string();
        input.parse::<Token![:]>()?;
        Ok((name, input.parse::<Type>()?))
    };
    let slots = Punctuated::<_, Token![,]>::parse_separated_nonempty_with(input, slot)?;
    Ok(slots.into_iter().collect())
}

/// The contents of `buffer_export!`.
fn buffer(
    input: ParseStream<'_>,
    module: &Module<'_>,
    at: &dyn Fn(Span) -> String,
) -> syn::Result<Export> {
    let attrs = input.call(Attribute::parse_outer)?;
    input.parse::<Token![fn]>()?;
    let ident = input.parse::<Ident>()?;
    let fail = |e: String| syn::Error::new(ident.span(), e);
    let facts = facts(&attrs).map_err(fail)?;
    let inner;
    syn::parenthesized!(inner in input);
    let kind = |input: ParseStream<'_>| {
        let name = input.parse::<Ident>()?.to_string();
        input.parse::<Token![:]>()?;
        Ok((name, Argument::Kind(input.parse()?)))
    };
    let arguments = Punctuated::<_, Token![,]>::parse_terminated_with(&inner, kind)?;
    let mut slots = Vec::new();
    if input.peek(Ident) {
        let word = input.parse::<Ident>()?;
        if word != "out" {
            return Err(syn::Error::new(word.span(), "expected `out`"));
        }
        let inner;
        syn::parenthesized!(inner in input);
        let groups =
            Punctuated::<_, Token![;]>::parse_separated_nonempty_with(&inner, slots_of_one_tuple)?;
        slots.extend(groups);
    }
    input.parse::<Token![->]>()?;
    let ty = input.parse::<Type>()?;
    input.parse::<Token![=>]>()?;
    // The handler and what follows say nothing about the signature.
    input.parse::<TokenStream>()?;
    Ok(Export {
        name: ident.to_string(),
        linked_as: None,
        path: format!("{}::{ident}", module.path),
        arguments: arguments.into_iter().collect(),
        slots,
        result: result(&ty),
        facts,
        place: at(ident.span()),
    })
}
