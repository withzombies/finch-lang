//! Only look at text inside checked spans or the leading comment of a
//! registered source file. Test declarations and private helpers never enter
//! the public inventory.

use super::{Example, Item, Kind, Source};
use finch_sema::{SourceMap, Span};

fn comment_line(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("//")?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

pub(super) fn example(path: &str, text: &str) -> Result<Example, String> {
    let mut title = Vec::new();
    let mut lines = text.lines().enumerate();
    let mut code = String::new();
    for (i, line) in lines.by_ref() {
        if line.is_empty() {
            continue;
        }
        let Some(body) = comment_line(line) else {
            break;
        };
        if body.trim() == "```finch" {
            for (_, next) in lines {
                let Some(content) = comment_line(next) else {
                    break;
                };
                if content.trim() == "```" {
                    if code.trim().is_empty() {
                        break;
                    }
                    return Ok(Example {
                        title: title.join(" "),
                        code,
                        line: i + 1,
                    });
                }
                code.push_str(content);
                code.push('\n');
            }
            return Err(format!(
                "{path}:{} has an empty or unclosed Finch example",
                i + 1
            ));
        }
        if !body.trim().is_empty() {
            title.push(body.trim());
        }
    }
    Err(format!(
        "{path} needs a runnable // ```finch example in its file header"
    ))
}

/// Keep Markdown backticks from the source doc comments. A declaration may
/// start mid-line, in which case the previous item's comment is unrelated.
fn documentation(text: &str) -> String {
    let mut lines = text.rsplit('\n');
    if lines.next().is_some_and(|s| !s.trim().is_empty()) {
        return String::new();
    }
    let mut doc = lines
        .map_while(|s| s.trim().strip_prefix("///"))
        .map(str::trim)
        .collect::<Vec<_>>();
    doc.reverse();
    doc.join(" ")
}

pub(super) fn source_item(
    map: &SourceMap,
    kind: Kind,
    name: &str,
    signature: String,
    span: Span,
) -> Item {
    let mut item = Item::new(kind, name, signature, String::new());
    if !span.is_dummy()
        && let Some(file) = map.get(span.file)
    {
        let line = file.line_index(span.start) + 1;
        item.source = Some(Source {
            path: file.name().to_owned(),
            line,
        });
        let prefix = file
            .source()
            .get(..span.start.to_usize())
            .unwrap_or_default();
        item.doc = documentation(prefix);
    }
    item
}

/// Preserve the author's labels, qualification, default values and where
/// clauses. A literal in a default argument can contain a brace. The lexer
/// already knows how to distinguish these from the beginning of a body.
pub(super) fn declaration(map: &SourceMap, span: Span) -> String {
    let text = map.snippet(span).unwrap_or_default();
    use finch_syntax::lexer::token::TokenKind;
    let mut depth = 0usize;
    let mut header = text;
    if text.contains('{') {
        for t in finch_syntax::lex(span.file, text, &mut finch_sema::DiagnosticBag::default()) {
            match t.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                TokenKind::LBrace if depth == 0 => {
                    header = text.get(..t.span.start.to_usize()).unwrap_or_default();
                    break;
                }
                _ => {}
            }
        }
    }
    header
        .trim()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}
