//! Token definitions, keywords, and lexical metadata for Finch.

use finch_diagnostics::Span;

use super::cursor::Cursor;

/// Reserved keywords in Finch.
///
/// Contextual `actor` and `move`, and identifiers such as `type`, `scoped`, `onExit`, `withScope`,
/// `async`, `await`, `try`, `catch`, `throw`, `throws`, `defer`, and `mutating`
/// are deliberately NOT keywords and lex as [`TokenKind::Ident`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    Import,
    Pub,
    Func,
    Static,
    Init,
    Struct,
    Class,
    Enum,
    Case,
    Trait,
    Impl,
    For,
    Associatedtype,
    Typealias,
    Where,
    Let,
    Var,
    Weak,
    Return,
    If,
    Else,
    Guard,
    While,
    In,
    Match,
    Break,
    Continue,
    Par,
    SelfLower,
    SelfUpper,
    Any,
    True,
    False,
    Nil,
    Underscore,
}

impl Keyword {
    /// Looks up a reserved keyword from its exact source spelling.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "import" => Some(Self::Import),
            "pub" => Some(Self::Pub),
            "func" => Some(Self::Func),
            "static" => Some(Self::Static),
            "init" => Some(Self::Init),
            "struct" => Some(Self::Struct),
            "class" => Some(Self::Class),
            "enum" => Some(Self::Enum),
            "case" => Some(Self::Case),
            "trait" => Some(Self::Trait),
            "impl" => Some(Self::Impl),
            "for" => Some(Self::For),
            "associatedtype" => Some(Self::Associatedtype),
            "typealias" => Some(Self::Typealias),
            "where" => Some(Self::Where),
            "let" => Some(Self::Let),
            "var" => Some(Self::Var),
            "weak" => Some(Self::Weak),
            "return" => Some(Self::Return),
            "if" => Some(Self::If),
            "else" => Some(Self::Else),
            "guard" => Some(Self::Guard),
            "while" => Some(Self::While),
            "in" => Some(Self::In),
            "match" => Some(Self::Match),
            "break" => Some(Self::Break),
            "continue" => Some(Self::Continue),
            "par" => Some(Self::Par),
            "self" => Some(Self::SelfLower),
            "Self" => Some(Self::SelfUpper),
            "any" => Some(Self::Any),
            "true" => Some(Self::True),
            "false" => Some(Self::False),
            "nil" => Some(Self::Nil),
            "_" => Some(Self::Underscore),
            _ => None,
        }
    }

    /// Returns the source spelling of this keyword.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Pub => "pub",
            Self::Func => "func",
            Self::Static => "static",
            Self::Init => "init",
            Self::Struct => "struct",
            Self::Class => "class",
            Self::Enum => "enum",
            Self::Case => "case",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::For => "for",
            Self::Associatedtype => "associatedtype",
            Self::Typealias => "typealias",
            Self::Where => "where",
            Self::Let => "let",
            Self::Var => "var",
            Self::Weak => "weak",
            Self::Return => "return",
            Self::If => "if",
            Self::Else => "else",
            Self::Guard => "guard",
            Self::While => "while",
            Self::In => "in",
            Self::Match => "match",
            Self::Break => "break",
            Self::Continue => "continue",
            Self::Par => "par",
            Self::SelfLower => "self",
            Self::SelfUpper => "Self",
            Self::Any => "any",
            Self::True => "true",
            Self::False => "false",
            Self::Nil => "nil",
            Self::Underscore => "_",
        }
    }
}

/// Numeric radix of an integer literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntBase {
    Decimal,
    Hex,
    Binary,
    Octal,
}

/// Lexical token kinds produced by the Finch lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    // Keywords & identifiers
    Kw(Keyword),
    Ident(String),

    // Literals
    IntLit {
        raw: String,
        value: u128,
        base: IntBase,
    },
    FloatLit {
        raw: String,
    },
    /// String literal without fields.
    StringLit(String),
    /// Opening delimiter of an f-string.
    StringStart,
    /// Literal text segment inside an f-string.
    StringSegment(String),
    /// Brace delimiters of a field.
    FieldStart,
    FieldEnd,
    /// Brace delimiters of a computed width or precision inside a field.
    DimensionStart,
    DimensionEnd,
    /// A conversion suffix such as `!r`, kept distinct from force unwrap.
    FormatConversion(char),
    /// A single grapheme in the literal portion of a format specification.
    FormatAtom(String),
    /// Closing delimiter of an f-string.
    StringEnd,

    /// Single `///` documentation comment line (trimmed of `///` and one optional leading space).
    DocComment(String),

    // Multi-character operators & punctuation (longest-match)
    QuestionDot,        // ?.
    QuestionQuestion,   // ??
    AmpPlus,            // &+
    AmpMinus,           // &-
    AmpStar,            // &*
    DotDotLt,           // ..<
    DotDotDot,          // ...
    Arrow,              // ->
    FatArrow,           // =>
    PlusEq,             // +=
    MinusEq,            // -=
    StarEq,             // *=
    SlashEq,            // /=
    PercentEq,          // %=
    AmpPlusEq,          // &+=
    AmpMinusEq,         // &-=
    AmpStarEq,          // &*=
    AmpEq,              // &=
    PipeEq,             // |=
    CaretEq,            // ^=
    LtLtEq,             // <<=
    GtGtEq,             // >>=
    QuestionQuestionEq, // ??=
    AmpAmpEq,           // &&=
    PipePipeEq,         // ||=
    EqEq,               // ==
    BangEq,             // !=
    LtEq,               // <=
    GtEq,               // >=
    AmpAmp,             // &&
    PipePipe,           // ||
    LtLt,               // <<
    GtGt,               // >>

    // Single-character operators & punctuation
    Question, // ?
    Bang,     // !
    Plus,     // +
    Minus,    // -
    Star,     // *
    Slash,    // /
    Percent,  // %
    Lt,       // <
    Gt,       // >
    Amp,      // &
    Pipe,     // |
    Caret,    // ^
    Tilde,    // ~
    Eq,       // =
    Colon,    // :
    Comma,    // ,
    Dot,      // .
    Semi,     // ;
    At,       // @
    Hash,     // #
    LParen,   // (
    RParen,   // )
    LBracket, // [
    RBracket, // ]
    LBrace,   // {
    RBrace,   // }

    /// Virtual statement separator synthesized by [`crate::lexer::newlines`].
    VirtualSemi,

    /// End of file sentinel.
    Eof,
}

impl TokenKind {
    /// Moves any heap-allocated `String` payload out of `self`, leaving an
    /// empty `String` with the same `TokenKind` discriminant in place.
    pub(crate) fn take_payload(&mut self) -> Self {
        match self {
            Self::Ident(s) => Self::Ident(std::mem::take(s)),
            Self::IntLit { raw, value, base } => Self::IntLit {
                raw: std::mem::take(raw),
                value: *value,
                base: *base,
            },
            Self::FloatLit { raw } => Self::FloatLit {
                raw: std::mem::take(raw),
            },
            Self::StringLit(s) => Self::StringLit(std::mem::take(s)),
            Self::StringSegment(s) => Self::StringSegment(std::mem::take(s)),
            Self::FormatAtom(s) => Self::FormatAtom(std::mem::take(s)),
            Self::DocComment(s) => Self::DocComment(std::mem::take(s)),
            other => other.clone(),
        }
    }
}

/// Operators and punctuation, longest first so that the first match wins.
macro_rules! punctuation {
    ($($name:ident = $($byte:literal)+,)+) => {
        /// A token whose spelling is fixed and is not a word.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum PunctKind {
            $($name,)+
        }

        impl PunctKind {
            pub const ALL: &[Self] = &[$(Self::$name,)+];

            pub const fn text(self) -> &'static str {
                const fn ascii(bytes: &'static [u8]) -> &'static str {
                    match std::str::from_utf8(bytes) {
                        Ok(text) => text,
                        Err(_) => "",
                    }
                }
                match self {
                    $(Self::$name => const { ascii(&[$($byte),+]) },)+
                }
            }

            /// Consume the operator or punctuation at the cursor.
            pub fn eat(cursor: &mut Cursor<'_>) -> Option<Self> {
                let (kind, len) = match cursor.rest().as_bytes() {
                    $([$($byte,)+ ..] => (Self::$name, [$($byte),+].len()),)+
                    _ => return None,
                };
                for _ in 0..len {
                    cursor.bump();
                }
                Some(kind)
            }
        }

        impl From<PunctKind> for TokenKind {
            fn from(kind: PunctKind) -> Self {
                match kind {
                    $(PunctKind::$name => Self::$name,)+
                }
            }
        }
    };
}

punctuation! {
    DotDotLt = b'.' b'.' b'<',
    DotDotDot = b'.' b'.' b'.',
    AmpPlusEq = b'&' b'+' b'=',
    AmpMinusEq = b'&' b'-' b'=',
    AmpStarEq = b'&' b'*' b'=',
    LtLtEq = b'<' b'<' b'=',
    GtGtEq = b'>' b'>' b'=',
    QuestionQuestionEq = b'?' b'?' b'=',
    AmpAmpEq = b'&' b'&' b'=',
    PipePipeEq = b'|' b'|' b'=',
    QuestionDot = b'?' b'.',
    QuestionQuestion = b'?' b'?',
    AmpPlus = b'&' b'+',
    AmpMinus = b'&' b'-',
    AmpStar = b'&' b'*',
    Arrow = b'-' b'>',
    FatArrow = b'=' b'>',
    PlusEq = b'+' b'=',
    MinusEq = b'-' b'=',
    StarEq = b'*' b'=',
    SlashEq = b'/' b'=',
    PercentEq = b'%' b'=',
    AmpEq = b'&' b'=',
    PipeEq = b'|' b'=',
    CaretEq = b'^' b'=',
    EqEq = b'=' b'=',
    BangEq = b'!' b'=',
    LtEq = b'<' b'=',
    GtEq = b'>' b'=',
    AmpAmp = b'&' b'&',
    PipePipe = b'|' b'|',
    LtLt = b'<' b'<',
    GtGt = b'>' b'>',
    Question = b'?',
    Bang = b'!',
    Plus = b'+',
    Minus = b'-',
    Star = b'*',
    Slash = b'/',
    Percent = b'%',
    Lt = b'<',
    Gt = b'>',
    Amp = b'&',
    Pipe = b'|',
    Caret = b'^',
    Tilde = b'~',
    Eq = b'=',
    Colon = b':',
    Comma = b',',
    Dot = b'.',
    Semi = b';',
    At = b'@',
    Hash = b'#',
    LParen = b'(',
    RParen = b')',
    LBracket = b'[',
    RBracket = b']',
    LBrace = b'{',
    RBrace = b'}',
}

impl TokenKind {
    /// Human-readable description for parser diagnostics.
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Kw(kw) => kw.as_str(),
            Self::Ident(_) => "identifier",
            Self::IntLit { .. } => "integer literal",
            Self::FloatLit { .. } => "float literal",
            Self::StringLit(_) | Self::StringStart => "string literal",
            Self::StringSegment(_) => "string segment",
            Self::FieldStart => "opening field brace",
            Self::FieldEnd => "closing field brace",
            Self::DimensionStart => "opening width or precision brace",
            Self::DimensionEnd => "closing width or precision brace",
            Self::FormatConversion(_) => "format conversion",
            Self::FormatAtom(_) => "format character",
            Self::StringEnd => "closing quote",
            Self::DocComment(_) => "doc comment",
            Self::QuestionDot => "`?.`",
            Self::QuestionQuestion => "`??`",
            Self::AmpPlus => "`&+`",
            Self::AmpMinus => "`&-`",
            Self::AmpStar => "`&*`",
            Self::DotDotLt => "`..<`",
            Self::DotDotDot => "`...`",
            Self::Arrow => "`->`",
            Self::FatArrow => "`=>`",
            Self::PlusEq => "`+=`",
            Self::MinusEq => "`-=`",
            Self::StarEq => "`*=`",
            Self::SlashEq => "`/=`",
            Self::PercentEq => "`%=`",
            Self::AmpPlusEq => "`&+=`",
            Self::AmpMinusEq => "`&-=`",
            Self::AmpStarEq => "`&*=`",
            Self::AmpEq => "`&=`",
            Self::PipeEq => "`|=`",
            Self::CaretEq => "`^=`",
            Self::LtLtEq => "`<<=`",
            Self::GtGtEq => "`>>=`",
            Self::QuestionQuestionEq => "`??=`",
            Self::AmpAmpEq => "`&&=`",
            Self::PipePipeEq => "`||=`",
            Self::EqEq => "`==`",
            Self::BangEq => "`!=`",
            Self::LtEq => "`<=`",
            Self::GtEq => "`>=`",
            Self::AmpAmp => "`&&`",
            Self::PipePipe => "`||`",
            Self::LtLt => "`<<`",
            Self::GtGt => "`>>`",
            Self::Question => "`?`",
            Self::Bang => "`!`",
            Self::Plus => "`+`",
            Self::Minus => "`-`",
            Self::Star => "`*`",
            Self::Slash => "`/`",
            Self::Percent => "`%`",
            Self::Lt => "`<`",
            Self::Gt => "`>`",
            Self::Amp => "`&`",
            Self::Pipe => "`|`",
            Self::Caret => "`^`",
            Self::Tilde => "`~`",
            Self::Eq => "`=`",
            Self::Colon => "`:`",
            Self::Comma => "`,`",
            Self::Dot => "`.`",
            Self::Semi => "`;`",
            Self::At => "`@`",
            Self::Hash => "`#`",
            Self::LParen => "`(`",
            Self::RParen => "`)`",
            Self::LBracket => "`[`",
            Self::RBracket => "`]`",
            Self::LBrace => "`{`",
            Self::RBrace => "`}`",
            Self::VirtualSemi => "newline",
            Self::Eof => "end of file",
        }
    }
}

/// A single lexed token with byte span and leading whitespace/newline metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    /// `true` if any horizontal whitespace, newline, or comment immediately preceded this token.
    pub has_leading_whitespace: bool,
    /// `true` if at least one line break preceded this token since the previous token.
    pub has_leading_newline: bool,
}

impl Token {
    /// Creates a new token.
    pub fn new(
        kind: TokenKind,
        span: Span,
        has_leading_whitespace: bool,
        has_leading_newline: bool,
    ) -> Self {
        Self {
            kind,
            span,
            has_leading_whitespace,
            has_leading_newline,
        }
    }

    /// Returns `true` if this token is the given keyword.
    pub fn is_kw(&self, kw: Keyword) -> bool {
        self.kind == TokenKind::Kw(kw)
    }
}
