//! The compiler is the source of truth for the standard library reference.
//! Analyze the production import graph once per book, then feed the examples
//! through the very same doctest path as handwritten chapters.

#[cfg(test)]
mod audit;
mod collect;
#[cfg(test)]
mod durations;
mod native;
#[cfg(test)]
mod printable;
mod render;
#[cfg(test)]
mod sendable;
mod source;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod variants;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use finch_sema::SupportedTarget;

use crate::DriverError;

const MARKER: &str = "<!-- finch-api:";

/// Rendered line start (byte offset) to the file and 1-based line that
/// supplied it. Record original Markdown lines and generated opening fences
/// only. The Markdown parser decides which fences actually become doctests.
pub(crate) type Origins = BTreeMap<usize, (PathBuf, usize)>;

#[derive(Default)]
pub(crate) struct Reference {
    modules: Option<BTreeMap<String, Module>>,
}

#[derive(Default)]
struct Module {
    /// One key per top-level type, constant or function. Overloads stay together.
    items: BTreeMap<String, Vec<Item>>,
    examples: BTreeMap<String, Example>,
}

struct Example {
    title: String,
    code: String,
    line: usize,
}

#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Kind {
    Primitive,
    Struct,
    Class,
    Actor,
    Enum,
    Trait,
    Handle,
    Alias,
    Constant,
    Function,
    Case,
    Field,
    Property,
    AssociatedType,
    Initializer,
    Static,
    Method,
    Requirement,
    Implementation,
}

struct Item {
    name: String,
    kind: Kind,
    signature: String,
    doc: String,
    source: Option<Source>,
    members: Vec<Item>,
    selector: Option<String>,
    traits: BTreeSet<Link>,
    implementors: BTreeSet<Link>,
}

impl Item {
    fn new(kind: Kind, name: &str, signature: String, doc: String) -> Self {
        Self {
            kind,
            name: name.to_owned(),
            signature,
            doc,
            source: None,
            members: Vec::new(),
            selector: None,
            traits: BTreeSet::new(),
            implementors: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
struct Link {
    text: String,
    href: String,
}

impl Link {
    fn new(module: &str, symbol: &str, text: String) -> Self {
        Self {
            text,
            href: format!("{module}.html#api-{module}-{symbol}"),
        }
    }
}

struct Source {
    path: String,
    line: usize,
}

impl Module {
    fn add(&mut self, item: Item) {
        self.items.entry(item.name.clone()).or_default().push(item);
    }

    fn owner(&mut self, name: &str) -> Option<&mut Item> {
        self.items
            .get_mut(name)?
            .iter_mut()
            .find(|i| i.kind < Kind::Constant)
    }
}

impl Reference {
    /// Each generated page has a small, linkable Markdown chapter checked
    /// into the book. Leave unrelated Markdown and ordinary doctests alone.
    pub(crate) fn expand(
        &mut self,
        path: &Path,
        markdown: &mut String,
        target: SupportedTarget,
    ) -> Result<Origins, DriverError> {
        let mut origins = Origins::new();
        if !markdown.contains(MARKER) {
            return Ok(origins);
        }
        let error = |message: String| DriverError::Io {
            action: "generate standard library reference for",
            path: path.to_owned(),
            source: std::io::Error::other(message),
        };
        if self.modules.is_none() {
            self.modules = Some(collect::load(target).map_err(error)?);
        }
        let Some(modules) = &self.modules else {
            return Ok(origins);
        };
        let mut out = String::new();
        for (i, line) in markdown.lines().enumerate() {
            if let Some(key) = line.trim().strip_prefix(MARKER) {
                let name = key
                    .strip_suffix(" -->")
                    .ok_or_else(|| error(format!("invalid marker {line}")))?;
                if name == "index" {
                    render::index(&mut out, modules);
                } else if let Some(module) = modules.get(name) {
                    render::module(&mut out, name, module, &mut origins);
                } else {
                    return Err(error(format!("unknown module `{name}`")));
                }
            } else {
                origins.insert(out.len(), (path.to_owned(), i + 1));
                out.push_str(line);
                out.push('\n');
            }
        }
        *markdown = out;
        Ok(origins)
    }
}
