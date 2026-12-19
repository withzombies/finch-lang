//! The same byte-oriented glob matcher drives ordinary searches and
//! copyTree exclusions. Compile exclusions once, before opening any entries.

enum Token {
    Literal(u8),
    Byte,
    Star,
    Tree,
    Directories,
    Class {
        negative: bool,
        ranges: Vec<(u8, u8)>,
    },
}

fn class_at(pattern: &[u8], mut at: usize) -> Option<(Token, usize)> {
    let negative = matches!(pattern.get(at), Some(b'!' | b'^'));
    at += usize::from(negative);
    let mut ranges = Vec::new();
    while let Some(&b) = pattern.get(at) {
        if b == b']' && !ranges.is_empty() {
            return Some((Token::Class { negative, ranges }, at + 1));
        }
        if pattern.get(at + 1) == Some(&b'-')
            && let Some(&end) = pattern.get(at + 2)
            && end != b']'
        {
            ranges.push((b, end));
            at += 3;
        } else {
            ranges.push((b, b));
            at += 1;
        }
    }
    None
}

pub(super) struct Pattern(Vec<Token>);

impl Pattern {
    pub(super) fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut tokens = Vec::new();
        let mut i = 0;
        while let Some(&ch) = bytes.get(i) {
            i += 1;
            let token = match ch {
                b'*' if bytes.get(i) == Some(&b'*') => {
                    while bytes.get(i) == Some(&b'*') {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'/') {
                        i += 1;
                        Token::Directories
                    } else {
                        Token::Tree
                    }
                }
                b'*' => Token::Star,
                b'?' => Token::Byte,
                b'[' => match class_at(bytes, i) {
                    Some((class, end)) => {
                        i = end;
                        class
                    }
                    None => Token::Literal(ch),
                },
                _ => Token::Literal(ch),
            };
            tokens.push(token);
        }
        Self(tokens)
    }

    pub(super) fn matches(&self, text: &str) -> bool {
        let s = text.as_bytes();
        let n = s.len();
        let mut after = vec![false; n + 1];
        let mut current = vec![false; n + 1];
        after[n] = true;
        for token in self.0.iter().rev() {
            // after[i] is the match of the remaining pattern at byte i.
            current[n] =
                after[n] && matches!(token, Token::Star | Token::Tree | Token::Directories);
            let mut past_separator = false;
            for i in (0..n).rev() {
                let b = s[i];
                if b == b'/' {
                    past_separator = current[i + 1];
                }
                current[i] = match token {
                    Token::Literal(expected) => b == *expected && after[i + 1],
                    Token::Byte => b != b'/' && after[i + 1],
                    Token::Star => after[i] || (b != b'/' && current[i + 1]),
                    Token::Tree => after[i] || current[i + 1],
                    Token::Directories => after[i] || past_separator,
                    Token::Class { negative, ranges } => {
                        b != b'/'
                            && after[i + 1]
                            && (ranges.iter().any(|&(lo, hi)| lo <= b && b <= hi) != *negative)
                    }
                };
            }
            std::mem::swap(&mut after, &mut current);
        }
        after[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_globs_and_name_exclusions_agree() {
        for (pattern, name, expected) in [
            ("**/*.finch", "root.finch", true),
            ("**/*.finch", "a/b/c/main.finch", true),
            ("*.finch", "a/main.finch", false),
            ("a/**/b", "a/b", true),
            ("a/**/b", "a/bc", false),
            ("[!A-Z]?", "X2", false),
            ("[^A-Z]?", "x2", true),
            ("[a-z0-9]", "2", true),
            ("a[", "a[", true),
            ("[]-]", "]", true),
            ("??", "é", true),
            ("?", "é", false),
            ("**/", "a", false),
            ("**/", "a/", true),
            ("***", "", true),
            ("***", "./x", true),
        ] {
            assert_eq!(
                Pattern::new(pattern).matches(name),
                expected,
                "{pattern} against {name}"
            );
        }
    }
}
