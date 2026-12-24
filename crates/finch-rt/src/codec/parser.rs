//! Parse strict RFC 8259 JSON into the decoder's flat tree. The contents of all
//! open containers lie on two stacks and move to the tree when their container
//! ends. Nesting never grows the native call stack, even when dropping a
//! partial document after a syntax error.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use super::tree::{Field, Keys, Span};
use super::{CodecNode, ParseErr, Tree, place, too_deep};

pub(crate) mod string;

#[cfg(test)]
mod tests;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// How many arrays and records may be open at once.
    max_depth: usize,
    tree: Tree,
    /// The finished elements of the open arrays, outermost first.
    items: Vec<usize>,
    /// The finished entries of the open records.
    fields: Vec<Field>,
}

/// An open container knows where its contents begin on their stack. A field's
/// name is pending until its value and separator have been read.
enum Parent {
    Array { first: usize },
    Field { record: Record, key: Span },
}

struct Record {
    first: usize,
    keys: Keys,
}

enum Step {
    ReadChild(Parent),
    Complete(usize),
}

pub(super) fn json(input: &str, max_depth: usize) -> Result<(Tree, usize), ParseErr> {
    Parser::new(input, max_depth).parse_root()
}

/// See [`super::place::rt_codec_json_duplicate_path`].
pub(super) fn duplicate_path(input: &str) -> *mut BufferHeader {
    let mut open = Vec::new();
    // The first reading found a repeated key, so the depth was in order.
    let mut parser = Parser::new(input, usize::MAX);
    let parsed = parser.parse_document(&mut open);
    // The object itself is closed by the error. The rest are around it.
    let (Err(ParseErr::DuplicateKey(_)), false) = (parsed, open.is_empty()) else {
        return EMPTY_BUFFER_HANDLE;
    };
    // The elements of an array end where those of the next one inside begin.
    let mut end = parser.items.len();
    let mut steps: Vec<_> = open
        .iter()
        .rev()
        .map(|parent| match parent {
            Parent::Array { first } => {
                let count = end - first;
                end = *first;
                place::Step::Position(count)
            }
            Parent::Field { key, .. } => place::Step::Key(parser.tree.text(*key)),
        })
        .collect();
    steps.reverse();
    place::text(&steps)
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, max_depth: usize) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            max_depth,
            tree: Tree {
                nodes: Vec::with_capacity(input.len().min(16)),
                text: String::with_capacity(input.len().min(256)),
                ..Tree::default()
            },
            items: Vec::new(),
            fields: Vec::new(),
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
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
        let index = self.tree.nodes.len();
        self.tree.nodes.push(node);
        Step::Complete(index)
    }

    fn parse_root(mut self) -> Result<(Tree, usize), ParseErr> {
        let root = self.parse_document(&mut Vec::new())?;
        Ok((self.tree, root))
    }

    /// `parents` holds the open containers, also after an error.
    fn parse_document(&mut self, parents: &mut Vec<Parent>) -> Result<usize, ParseErr> {
        self.skip_ws();
        if self.peek().is_none() {
            return Err(ParseErr::Syntax("empty JSON input".to_owned()));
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
            return Err(ParseErr::Syntax(format!(
                "trailing bytes at byte offset {}",
                self.pos
            )));
        }
        Ok(root)
    }

    /// `depth` counts the containers around this value.
    fn parse_value(&mut self, depth: usize) -> Result<Step, ParseErr> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(ParseErr::Syntax("unexpected end of JSON input".to_owned()));
        };
        if b == b'"' {
            let s = self.parse_string()?;
            return Ok(self.push_node(CodecNode::Str(s)));
        }
        match b {
            b'{' => {
                self.check_depth(depth)?;
                self.start_record()
            }
            b'[' => {
                self.check_depth(depth)?;
                self.pos += 1;
                self.skip_ws();
                let first = self.items.len();
                if self.consume(b']') {
                    Ok(self.finish_array(first))
                } else {
                    Ok(Step::ReadChild(Parent::Array { first }))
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

    fn start_record(&mut self) -> Result<Step, ParseErr> {
        self.pos += 1; // '{'
        self.skip_ws();
        let record = Record {
            first: self.fields.len(),
            keys: Keys::default(),
        };
        if self.consume(b'}') {
            return Ok(self.finish_record(record));
        }
        self.read_field(record)
    }

    fn read_field(&mut self, record: Record) -> Result<Step, ParseErr> {
        self.skip_ws();
        let key = self.parse_string()?;
        self.skip_ws();
        if !self.consume(b':') {
            let key = self.tree.text(key);
            return Err(ParseErr::Syntax(format!(
                "expected ':' after key \"{key}\" at offset {}",
                self.pos
            )));
        }
        Ok(Step::ReadChild(Parent::Field { record, key }))
    }

    fn finish_record(&mut self, record: Record) -> Step {
        let fields = move_end(&mut self.fields, record.first, &mut self.tree.fields);
        self.push_node(CodecNode::Object(fields))
    }

    fn finish_array(&mut self, first: usize) -> Step {
        let items = move_end(&mut self.items, first, &mut self.tree.items);
        self.push_node(CodecNode::Array(items))
    }

    fn attach(&mut self, parent: Parent, child: usize) -> Result<Step, ParseErr> {
        self.skip_ws();
        match parent {
            Parent::Array { first } => {
                self.items.push(child);
                if self.consume(b']') {
                    Ok(self.finish_array(first))
                } else if self.consume(b',') {
                    Ok(Step::ReadChild(Parent::Array { first }))
                } else {
                    Err(ParseErr::Syntax(format!(
                        "expected ',' or ']' in array at offset {}",
                        self.pos
                    )))
                }
            }
            Parent::Field { mut record, key } => {
                let known = self.fields.get(record.first..).unwrap_or_default();
                if record.keys.repeats(&self.tree.text, known, key) {
                    return Err(ParseErr::DuplicateKey(self.tree.text(key).to_owned()));
                }
                self.fields.push(Field { key, value: child });
                if self.consume(b'}') {
                    Ok(self.finish_record(record))
                } else if self.consume(b',') {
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

    fn parse_literal(&mut self, lit: &[u8], node: CodecNode) -> Result<Step, ParseErr> {
        if self
            .bytes
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(lit))
        {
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
        let text = self
            .bytes
            .get(start..self.pos)
            .and_then(|slice| std::str::from_utf8(slice).ok())
            .ok_or_else(|| ParseErr::Syntax("invalid number bytes".to_owned()))?;
        if !is_float && let Some(node) = text.parse().ok().and_then(integer) {
            return Ok(self.push_node(node));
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

/// No Finch integer holds more than these two. A larger number still decodes
/// as a `Float64`.
fn integer(n: i128) -> Option<CodecNode> {
    let signed = i64::try_from(n).ok().map(CodecNode::Int);
    signed.or_else(|| u64::try_from(n).ok().map(CodecNode::Unsigned))
}

/// Move the contents of a finished container from their stack to the tree.
fn move_end<T>(stack: &mut Vec<T>, first: usize, list: &mut Vec<T>) -> Span {
    let start = list.len();
    list.extend(stack.drain(first..));
    Span {
        start,
        len: list.len() - start,
    }
}
