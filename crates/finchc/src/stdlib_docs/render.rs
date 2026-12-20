//! Render compact reference entries. Declarations are highlighted HTML,
//! examples are real Markdown fences so doctests see precisely what readers see.

use super::{Item, Kind, Module, Origins, Source};
use std::collections::BTreeMap;

const SOURCE: &str = "https://github.com/withzombies/finch-lang/blob/main";

fn html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn prose(s: &str) -> String {
    let mut out = String::new();
    let mut parts = s.split('`');
    while let Some(text) = parts.next() {
        out.push_str(&html(text));
        if let Some(code) = parts.next() {
            out.push_str(&format!("<code>{}</code>", html(code)));
        }
    }
    out
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Primitive => "Built-in types",
            Self::Struct => "Structs",
            Self::Class => "Classes",
            Self::Actor => "Actors",
            Self::Enum => "Enums",
            Self::Trait => "Traits",
            Self::Handle => "Runtime types",
            Self::Alias => "Type aliases",
            Self::Constant => "Constants",
            Self::Function => "Functions",
            Self::Case => "Cases",
            Self::Field => "Fields",
            Self::Property => "Properties",
            Self::AssociatedType => "Associated types",
            Self::Initializer => "Initializers",
            Self::Static => "Static methods",
            Self::Method => "Methods",
            Self::Requirement => "Trait methods",
            Self::Implementation => "Trait implementations",
        }
    }
}

/// Keep the first overload at a short, stable link. Subsequent signatures
/// receive unique suffixes in lexical order, independent of hash iteration.
struct Entry<'a> {
    item: &'a Item,
    id: String,
}

fn entries<'a>(prefix: &str, items: impl Iterator<Item = &'a Item>) -> Vec<Entry<'a>> {
    let mut names = BTreeMap::new();
    let mut sorted = items.collect::<Vec<_>>();
    sorted.sort_by_key(|i| (i.kind, &i.name, &i.signature, &i.traits));
    sorted
        .into_iter()
        .map(|item| {
            let n = names.entry(&item.name).or_insert(0usize);
            *n += 1;
            let mut id = format!("{prefix}-{}", item.name);
            if *n > 1 {
                id.push_str(&format!("-{n}"));
            }
            Entry { item, id }
        })
        .collect()
}

fn top<'a>(name: &str, module: &'a Module) -> Vec<Entry<'a>> {
    entries(&format!("api-{name}"), module.items.values().flatten())
}

pub(super) fn index(out: &mut String, modules: &BTreeMap<String, Module>) {
    // An HTML data block keeps the site static, offline-capable and searchable
    // on first load. Only the index page pays for the cross-module inventory.
    let mut names = Vec::new();
    for (name, module) in modules {
        for e in top(name, module) {
            let item = e.item;
            names.push((
                name,
                item.selector.as_ref().unwrap_or(&item.name).clone(),
                e.id.clone(),
                item.kind.label(),
            ));
            for child in entries(&e.id, item.members.iter()) {
                let key = format!(
                    "{}.{}",
                    item.name,
                    child.item.selector.as_ref().unwrap_or(&child.item.name)
                );
                names.push((name, key, child.id, child.item.kind.label()));
            }
        }
    }
    let count = names.len();
    if let Ok(json) = serde_json::to_string(&names) {
        let safe = json
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026");
        out.push_str(&format!(
            "<script type=\"application/json\" id=\"finch-symbols\">{safe}</script>\n\n"
        ));
    }
    let modules = modules.len() - 1;
    out.push_str(&format!("<div class=\"api-finder\" hidden><label for=\"api-query\">Search {count} declarations in the prelude and {modules} modules</label><input id=\"api-query\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"Try strings.parseFloat64, Request.get or Mutex\" aria-controls=\"api-results\"><div class=\"api-count\" role=\"status\"></div><ol id=\"api-results\"></ol></div>\n\n"));
}

fn example_id(name: &str, path: &str) -> String {
    let file = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".finch");
    format!("example-{name}-{file}")
}

fn links(out: &mut String, name: &str, entry: &Entry<'_>, module: &Module) {
    let title = html(&entry.item.name);
    out.push_str(&format!(
        "<span class=\"api-links\"><a href=\"#{}\" aria-label=\"Link to {title}\">#</a>",
        entry.id
    ));
    if let Some(Source { path, line }) = &entry.item.source {
        if let Some(ex) = module.examples.get(path) {
            let label = if ex.code.contains(&entry.item.name) {
                "Example"
            } else {
                "File example"
            };
            out.push_str(&format!(
                "<a href=\"#{}\">{label}</a>",
                example_id(name, path)
            ));
        }
        out.push_str(&format!(
            "<a href=\"{SOURCE}/{path}#L{line}\" title=\"{path}, line {line}\">Source</a>"
        ));
    }
    out.push_str("</span>");
}

fn declaration(out: &mut String, name: &str, entry: &Entry<'_>, module: &Module) {
    let item = entry.item;
    out.push_str("<div class=\"api-decl\">");
    links(out, name, entry, module);
    out.push_str(&format!(
        "<pre class=\"api-signature\"><code class=\"language-finch\">{}</code></pre></div>",
        html(&item.signature)
    ));
    if !item.doc.is_empty() {
        out.push_str(&format!("<p>{}</p>", prose(&item.doc)));
    }
    for (lead, links) in [
        ("Implements", &item.traits),
        ("Implemented by", &item.implementors),
    ] {
        if links.is_empty() {
            continue;
        }
        let list = links
            .iter()
            .map(|link| {
                format!(
                    "<a href=\"{}\"><code>{}</code></a>",
                    html(&link.href),
                    html(&link.text)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        if links.len() > 6 && item.kind == Kind::Trait {
            out.push_str(&format!("<details class=\"api-traits\"><summary>{lead} {} types</summary><p>{list}</p></details>",links.len()));
        } else {
            out.push_str(&format!("<p class=\"api-traits\">{lead} {list}</p>"));
        }
    }
}

fn article(out: &mut String, name: &str, entry: &Entry<'_>, module: &Module) {
    let item = entry.item;
    out.push_str(&format!(
        "<article id=\"{}\" class=\"api-entry\" data-symbol=\"{}\">",
        entry.id,
        html(&item.name)
    ));
    if item.kind < Kind::Constant {
        out.push_str(&format!(
            "<h3><a href=\"#{}\">{}</a></h3>",
            entry.id,
            html(&item.name)
        ));
    }
    declaration(out, name, entry, module);
    let mut previous = None;
    for member in entries(&entry.id, item.members.iter()) {
        let kind = member.item.kind;
        if kind == Kind::Implementation && Some(kind) != previous {
            out.push_str("<details class=\"api-impl\"><summary>Methods from traits</summary>");
        } else if Some(kind) != previous {
            out.push_str(&format!("<h4>{}</h4>", kind.label()));
        }
        previous = Some(kind);
        out.push_str(&format!(
            "<div class=\"api-member\" id=\"{}\" data-symbol=\"{}.{}\">",
            member.id,
            html(&item.name),
            html(&member.item.name)
        ));
        declaration(out, name, &member, module);
        out.push_str("</div>");
    }
    if previous == Some(Kind::Implementation) {
        out.push_str("</details>");
    }
    out.push_str("</article>\n\n");
}

pub(super) fn module(out: &mut String, name: &str, module: &Module, origins: &mut Origins) {
    let all = top(name, module);
    out.push_str(&format!("<nav class=\"api-jump\" aria-label=\"On this page\"><a href=\"index.html\">All modules</a><a href=\"index.html#api-query\">Search all APIs</a><a href=\"#examples-{name}\">Examples</a>"));
    let mut previous = None;
    for e in &all {
        let kind = e.item.kind;
        if Some(kind) != previous {
            out.push_str(&format!(
                "<a href=\"#group-{name}-{kind:?}\">{}</a>",
                kind.label()
            ));
            previous = Some(kind);
        }
    }
    out.push_str("</nav>\n\n");
    out.push_str(&format!("<div class=\"api-filter\" hidden><label for=\"filter-{name}\">Find in {name}</label><input type=\"search\" id=\"filter-{name}\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"Type a name or part of a signature\"><div role=\"status\" class=\"api-count\"></div></div>\n\n"));
    out.push_str("<div class=\"api-reference\">\n\n");
    let mut previous = None;
    for e in &all {
        let kind = e.item.kind;
        if Some(kind) != previous {
            out.push_str(&format!(
                "<h2 id=\"group-{name}-{kind:?}\">{}</h2>\n\n",
                kind.label()
            ));
            previous = Some(kind);
        }
        article(out, name, e, module);
    }
    out.push_str("</div>\n\n");
    out.push_str(&format!("<h2 id=\"examples-{name}\">Examples</h2>\n\n"));
    for (path, example) in &module.examples {
        let file = path.rsplit('/').next().unwrap_or(path);
        out.push_str(&format!("<h3 id=\"{}\" class=\"api-example\"><a href=\"{SOURCE}/{path}#L{}\">{file}</a></h3>\n\n", example_id(name, path),example.line));
        if !example.title.is_empty() {
            out.push_str(&format!("<p>{}</p>\n\n", prose(&example.title)));
        }
        origins.insert(out.len(), (path.into(), example.line));
        out.push_str(&format!("```finch\n{}```\n\n", example.code));
    }
}
