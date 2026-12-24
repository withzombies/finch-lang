//! Parse JSON and Tiny into the decoder's flat arena. Each open container
//! holds only completed child indices. Nesting never grows the native call
//! stack, even when dropping a partial document after a syntax error.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use super::{CodecNode, FieldMap, ParseErr, place, too_deep};

pub(crate) mod string;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Json,
    Tiny,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    format: Format,
    /// How many arrays and records may be open at once.
    max_depth: usize,
    nodes: Vec<CodecNode>,
}

/// A field's name is pending until its value and separator have been read.
/// Keep the larger record state out of the stack of array frames.
enum Parent {
    Array(Vec<usize>),
    Field(Box<Record>, String),
}

#[derive(Default)]
struct Record {
    type_name: Option<String>,
    keys: Vec<String>,
    entries: FieldMap,
}

enum Step {
    ReadChild(Parent),
    Complete(usize),
}

pub(super) fn json(input: &str, max_depth: usize) -> Result<(Vec<CodecNode>, usize), ParseErr> {
    Parser::new(input, Format::Json, max_depth).parse_root()
}

/// See [`super::place::rt_codec_json_duplicate_path`].
pub(super) fn duplicate_path(input: &str) -> *mut BufferHeader {
    let mut open = Vec::new();
    // The first reading found a repeated key, so the depth was in order.
    let parsed = Parser::new(input, Format::Json, usize::MAX).parse_document(&mut open);
    // The object itself is closed by the error. The rest are around it.
    let (Err(ParseErr::DuplicateKey(_)), false) = (parsed, open.is_empty()) else {
        return EMPTY_BUFFER_HANDLE;
    };
    let steps: Vec<_> = open
        .iter()
        .map(|parent| match parent {
            Parent::Array(items) => place::Step::Position(items.len()),
            Parent::Field(_, key) => place::Step::Key(key),
        })
        .collect();
    place::text(&steps)
}

pub(super) fn tiny(input: &str, max_depth: usize) -> Result<(Vec<CodecNode>, usize), ParseErr> {
    Parser::new(input, Format::Tiny, max_depth).parse_root()
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, format: Format, max_depth: usize) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            format,
            max_depth,
            nodes: Vec::new(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            let space = match self.format {
                Format::Json => matches!(b, b' ' | b'\t' | b'\r' | b'\n'),
                Format::Tiny => b.is_ascii_whitespace(),
            };
            if !space {
                break;
            }
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn consume(&mut self, b: u8) -> bool {
        if self.peek() != Some(b) {
            return false;
        }
        self.pos += 1;
        true
    }

    fn push_node(&mut self, node: CodecNode) -> Step {
        let index = self.nodes.len();
        self.nodes.push(node);
        Step::Complete(index)
    }

    fn parse_root(mut self) -> Result<(Vec<CodecNode>, usize), ParseErr> {
        let root = self.parse_document(&mut Vec::new())?;
        Ok((self.nodes, root))
    }

    /// `parents` holds the open containers, also after an error.
    fn parse_document(&mut self, parents: &mut Vec<Parent>) -> Result<usize, ParseErr> {
        self.skip_ws();
        if self.peek().is_none() {
            let msg = match self.format {
                Format::Json => "empty JSON input",
                Format::Tiny => "empty Tiny input",
            };
            return Err(ParseErr::Syntax(msg.to_owned()));
        }
        let mut step = self.parse_value(0)?;
        let root = loop {
            step = match step {
                Step::ReadChild(parent) => {
                    parents.push(parent);
                    self.parse_value(parents.len())?
                }
                Step::Complete(child) => {
                    let Some(parent) = parents.pop() else {
                        break child;
                    };
                    self.attach(parent, child)?
                }
            };
        };
        self.skip_ws();
        if self.peek().is_some() {
            let msg = match self.format {
                Format::Json => format!("trailing bytes at byte offset {}", self.pos),
                Format::Tiny => format!("trailing bytes in Tiny input at offset {}", self.pos),
            };
            return Err(ParseErr::Syntax(msg));
        }
        Ok(root)
    }

    /// `depth` counts the containers around this value.
    fn parse_value(&mut self, depth: usize) -> Result<Step, ParseErr> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            let msg = match self.format {
                Format::Json => "unexpected end of JSON input",
                Format::Tiny => "unexpected end of Tiny input",
            };
            return Err(ParseErr::Syntax(msg.to_owned()));
        };
        if b == b'"' {
            let s = self.parse_string()?;
            return Ok(self.push_node(CodecNode::Str(s)));
        }
        if self.format == Format::Tiny {
            return self.tiny_value(b, depth);
        }
        match b {
            b'{' => {
                self.check_depth(depth)?;
                self.start_record(None)
            }
            b'[' => {
                self.check_depth(depth)?;
                self.pos += 1;
                self.skip_ws();
                if self.consume(b']') {
                    Ok(self.push_node(CodecNode::Array(Vec::new())))
                } else {
                    Ok(Step::ReadChild(Parent::Array(Vec::new())))
                }
            }
            b't' => self.parse_literal(b"true", CodecNode::Bool(true)),
            b'f' => self.parse_literal(b"false", CodecNode::Bool(false)),
            b'n' => self.parse_literal(b"null", CodecNode::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(ParseErr::Syntax(format!(
                "unexpected character '{}' at offset {}",
                other as char, self.pos
            ))),
        }
    }

    /// A decoder calls itself once for each level, so a text that nests without
    /// end would use up the stack of its task.
    fn check_depth(&self, depth: usize) -> Result<(), ParseErr> {
        if depth < self.max_depth {
            return Ok(());
        }
        Err(ParseErr::Syntax(format!(
            "{} at byte offset {}",
            too_deep(self.max_depth),
            self.pos
        )))
    }

    fn start_record(&mut self, type_name: Option<String>) -> Result<Step, ParseErr> {
        self.pos += 1; // '{'
        self.skip_ws();
        let record = Record {
            type_name,
            ..Record::default()
        };
        if self.consume(b'}') {
            return Ok(self.finish_record(record));
        }
        self.read_field(Box::new(record))
    }

    fn read_field(&mut self, record: Box<Record>) -> Result<Step, ParseErr> {
        self.skip_ws();
        let (key, delimiter) = match self.format {
            Format::Json => (self.parse_string()?, b':'),
            Format::Tiny => (self.parse_ident()?, b'='),
        };
        self.skip_ws();
        if !self.consume(delimiter) {
            let msg = match self.format {
                Format::Json => format!("expected ':' after key \"{key}\" at offset {}", self.pos),
                Format::Tiny => format!("expected '=' after Tiny field `{key}`"),
            };
            return Err(ParseErr::Syntax(msg));
        }
        Ok(Step::ReadChild(Parent::Field(record, key)))
    }

    fn finish_record(&mut self, record: Record) -> Step {
        self.push_node(CodecNode::Object {
            type_name: record.type_name,
            keys: record.keys,
            entries: record.entries,
        })
    }

    fn attach(&mut self, parent: Parent, child: usize) -> Result<Step, ParseErr> {
        self.skip_ws();
        match parent {
            Parent::Array(mut elements) => {
                elements.push(child);
                if self.consume(b']') {
                    Ok(self.push_node(CodecNode::Array(elements)))
                } else if self.consume(b',') {
                    Ok(Step::ReadChild(Parent::Array(elements)))
                } else {
                    Err(ParseErr::Syntax(format!(
                        "expected ',' or ']' in array at offset {}",
                        self.pos
                    )))
                }
            }
            Parent::Field(mut record, key) => {
                // Tiny terminates every field, JSON separates adjacent fields.
                if self.format == Format::Tiny {
                    if !self.consume(b';') {
                        return Err(ParseErr::Syntax(format!(
                            "expected ';' after Tiny field `{key}`"
                        )));
                    }
                    self.skip_ws();
                }
                if record.entries.insert(key.clone(), child).is_some() {
                    return Err(ParseErr::DuplicateKey(key));
                }
                record.keys.push(key);
                if self.consume(b'}') {
                    Ok(self.finish_record(*record))
                } else if self.format == Format::Tiny || self.consume(b',') {
                    self.read_field(record)
                } else {
                    Err(ParseErr::Syntax(format!(
                        "expected ',' or '}}' in object at offset {}",
                        self.pos
                    )))
                }
            }
        }
    }

    fn parse_ident(&mut self) -> Result<String, ParseErr> {
        let start = self.pos;
        let Some(&first) = self.bytes.get(self.pos) else {
            return Err(ParseErr::Syntax("expected identifier".to_owned()));
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return Err(ParseErr::Syntax(format!(
                "invalid Tiny identifier at offset {start}"
            )));
        }
        self.pos += 1;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ParseErr::Syntax("invalid UTF-8 identifier".to_owned()))?;
        Ok(s.to_owned())
    }

    fn tiny_value(&mut self, b: u8, depth: usize) -> Result<Step, ParseErr> {
        match b {
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.pos += 1;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                let text = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| ParseErr::Syntax("invalid Tiny integer".to_owned()))?;
                let n = text
                    .parse::<i128>()
                    .map_err(|_| ParseErr::Syntax(format!("invalid Tiny integer: {text}")))?;
                Ok(self.push_node(CodecNode::Int(n)))
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                let ident = self.parse_ident()?;
                self.skip_ws();
                if self.peek() == Some(b'{') {
                    self.check_depth(depth)?;
                    self.start_record(Some(ident))
                } else {
                    match ident.as_str() {
                        "true" => Ok(self.push_node(CodecNode::Bool(true))),
                        "false" => Ok(self.push_node(CodecNode::Bool(false))),
                        "null" => Ok(self.push_node(CodecNode::Null)),
                        _ => Err(ParseErr::Syntax(format!(
                            "unexpected Tiny identifier `{ident}`"
                        ))),
                    }
                }
            }
            other => Err(ParseErr::Syntax(format!(
                "unexpected character '{}' in Tiny input",
                other as char
            ))),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], node: CodecNode) -> Result<Step, ParseErr> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(self.push_node(node))
        } else {
            Err(ParseErr::Syntax(format!(
                "invalid literal at offset {}",
                self.pos
            )))
        }
    }

    fn parse_number(&mut self) -> Result<Step, ParseErr> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(ParseErr::Syntax("leading zero in JSON number".to_owned()));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(ParseErr::Syntax(format!(
                    "invalid number at offset {start}"
                )));
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ParseErr::Syntax(
                    "expected digit after decimal point".to_owned(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ParseErr::Syntax("expected digit in exponent".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ParseErr::Syntax("invalid number bytes".to_owned()))?;
        if !is_float && let Ok(i) = text.parse::<i128>() {
            return Ok(self.push_node(CodecNode::Int(i)));
        }
        // Decimal overflow parses as infinity in Rust. Reject it here so
        // a decoded JSON number can also pass through the finite encoder.
        let f = text
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .ok_or_else(|| ParseErr::Syntax(format!("number out of range at offset {start}")))?;
        Ok(self.push_node(CodecNode::Float(f)))
    }
}
