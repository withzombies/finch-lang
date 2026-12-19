package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchTokens.*;

import com.intellij.lexer.LexerBase;
import com.intellij.psi.TokenType;
import com.intellij.psi.tree.IElementType;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * UTF-16 offsets, like the IntelliJ editor. Keep interpolation frames in an
 * interned table. A token's restart state is a small integer even when the
 * editor is inside an f-string nested in a raw multiline interpolation.
 */
public final class FinchLexer extends LexerBase {
    private static final Set<String> KEYWORDS = Set.of(
        "import", "pub", "func", "static", "init", "struct", "class", "enum", "case",
        "trait", "impl", "for", "associatedtype", "typealias", "where", "let", "var",
        "weak", "return", "if", "else", "guard", "while", "in", "match", "break",
        "continue", "par", "self", "Self", "any", "true", "false", "nil", "_"
    );

    private enum Kind { CODE, STRING, TEMPLATE, EXPRESSION, FIELD, SPEC }
    private record Mode(Kind kind, int parent, int hashes, int quotes, int depth) {
        Mode nested(int delta) { return new Mode(kind, parent, hashes, quotes, depth + delta); }
    }

    private final List<Mode> modes = new ArrayList<>();
    private final Map<Mode, Integer> indices = new HashMap<>();
    private CharSequence text = "";
    private int start;
    private int end;
    private int limit;
    private int state;
    private int next;
    private IElementType type;

    public FinchLexer() {
        intern(new Mode(Kind.CODE, 0, 0, 0, 0));
    }

    private int intern(Mode mode) {
        return indices.computeIfAbsent(mode, key -> {
            modes.add(key);
            return modes.size() - 1;
        });
    }

    @Override
    public void start(CharSequence buffer, int offset, int endOffset, int initialState) {
        text = buffer;
        limit = endOffset;
        end = offset;
        next = initialState;
        advance();
    }

    @Override public int getState() { return state; }
    @Override public int getTokenStart() { return start; }
    @Override public int getTokenEnd() { return end; }
    @Override public IElementType getTokenType() { return type; }
    @Override public CharSequence getBufferSequence() { return text; }
    @Override public int getBufferEnd() { return limit; }

    @Override
    public void advance() {
        start = end;
        state = next;
        if (end == limit) {
            type = null;
            return;
        }
        Mode mode = modes.get(state);
        type = switch (mode.kind) {
            case CODE, EXPRESSION, FIELD -> code(mode);
            case STRING, TEMPLATE -> string(mode);
            case SPEC -> formatSpec(mode);
        };
    }

    private char at(int pos) { return pos < limit ? text.charAt(pos) : '\0'; }

    private boolean take(char ch) {
        if (end == limit || at(end) != ch) return false;
        ++end;
        return true;
    }

    private int scalar(int pos) {
        char first = at(pos);
        return Character.isHighSurrogate(first) && Character.isLowSurrogate(at(pos + 1))
                ? Character.toCodePoint(first, at(pos + 1)) : first;
    }

    private IElementType code(Mode mode) {
        char c = at(start);
        if (Character.isWhitespace(c)) {
            while (Character.isWhitespace(at(end))) ++end;
            return TokenType.WHITE_SPACE;
        }
        if (c == '/' && at(end + 1) == '/') {
            boolean doc = at(end + 2) == '/' && at(end + 3) != '/';
            while (end < limit && at(end) != '\n' && at(end) != '\r') ++end;
            return doc ? DOC : COMMENT;
        }
        if (c == '/' && at(end + 1) == '*') return blockComment();
        if (c == '#' || c == '"' || (c == 'f' && at(end + 1) == '"')) {
            int quote = end;
            while (at(quote) == '#') ++quote;
            if (c == 'f') ++quote;
            if (at(quote) == '"') {
                int length = at(quote + 1) == '"' && at(quote + 2) == '"' ? 3 : 1;
                Kind kind = c == 'f' ? Kind.TEMPLATE : Kind.STRING;
                next = intern(new Mode(kind, state, c == '#' ? quote - end : 0, length, 0));
                end = quote + length;
                return QUOTE_OPEN;
            }
        }
        if (c == '@' || c == '#') {
            ++end;
            if (c == '#') while (take('#')) { /* unfinished raw delimiter */ }
            consumeName();
            return ANNOTATION;
        }
        if (c == '_' || Character.isAlphabetic(scalar(end))) return name();
        if (c >= '0' && c <= '9') return number();

        ++end;
        if (mode.kind == Kind.FIELD || mode.kind == Kind.EXPRESSION) {
            if (mode.depth == 0 && c == (mode.kind == Kind.FIELD ? '}' : ')')) {
                next = mode.parent;
                return INTERPOLATION_END;
            }
            if (mode.depth == 0 && c == ':' && mode.kind == Kind.FIELD) {
                next = intern(new Mode(Kind.SPEC, mode.parent, 0, 0, 0));
                return FORMAT;
            }
            if ("{[(".indexOf(c) >= 0) next = intern(mode.nested(1));
            if (mode.depth > 0 && "}])".indexOf(c) >= 0) next = intern(mode.nested(-1));
        }
        return switch (c) {
            case '{' -> LEFT_BRACE;
            case '}' -> RIGHT_BRACE;
            case '(' -> LEFT_PAREN;
            case ')' -> RIGHT_PAREN;
            case '[' -> LEFT_BRACKET;
            case ']' -> RIGHT_BRACKET;
            case ',' -> COMMA;
            case '.' -> {
                if (!take('.')) yield DOT;
                if (!take('<')) take('.');
                yield OPERATOR;
            }
            default -> {
                if (Character.isSupplementaryCodePoint(scalar(start))) ++end;
                yield OPERATOR;
            }
        };
    }

    private IElementType blockComment() {
        int depth = 1;
        end += 2;
        while (end < limit && depth > 0) {
            char ch = at(end++);
            if (ch == '/' && take('*')) ++depth;
            if (ch == '*' && take('/')) --depth;
        }
        return BLOCK_COMMENT;
    }

    private void consumeName() {
        while (end < limit) {
            int cp = scalar(end);
            if (cp != '_' && !Character.isAlphabetic(cp) && !Character.isDigit(cp)) break;
            end += Character.charCount(cp);
        }
    }

    private IElementType name() {
        consumeName();
        String word = text.subSequence(start, end).toString();
        if (KEYWORDS.contains(word)) return KEYWORD;
        int after = end;
        while (at(after) == ' ' || at(after) == '\t') ++after;
        // actor and move can also be ordinary identifiers and method names.
        if (after > end && (word.equals("actor") || word.equals("move"))
                && (at(after) == '_' || Character.isAlphabetic(scalar(after)))) return KEYWORD;
        if (Character.isUpperCase(scalar(start))) return TYPE;
        return at(after) == '(' ? CALL : NAME;
    }

    private void digits(int radix) {
        while (at(end) == '_' || Character.digit(at(end), radix) >= 0) ++end;
    }

    private IElementType number() {
        if (take('0')) {
            int base = switch (at(end)) {
                case 'x', 'X' -> 16;
                case 'b', 'B' -> 2;
                case 'o', 'O' -> 8;
                default -> 0;
            };
            if (base != 0) {
                ++end;
                digits(base);
                return NUMBER;
            }
        }
        digits(10);
        if (at(end) == '.' && Character.isDigit(at(end + 1))) {
            ++end;
            digits(10);
        }
        if (take('e') || take('E')) {
            if (!take('+')) take('-');
            digits(10);
        }
        return NUMBER;
    }

    private boolean repeated(int pos, char c, int count) {
        for (int i = 0; i < count; ++i) if (at(pos + i) != c) return false;
        return true;
    }

    private IElementType interpolate(Kind kind) {
        next = intern(new Mode(kind, state, 0, 0, 0));
        return INTERPOLATION_START;
    }

    private IElementType string(Mode mode) {
        while (end < limit) {
            char ch = at(end);
            if (ch == '"' && repeated(end, '"', mode.quotes)
                    && repeated(end + mode.quotes, '#', mode.hashes)) {
                if (end > start) break;
                end += mode.quotes + mode.hashes;
                next = mode.parent;
                return QUOTE_CLOSE;
            }
            if (ch == '\\' && repeated(end + 1, '#', mode.hashes)) {
                if (end > start) break;
                end += 1 + mode.hashes;
                if (take('(')) return interpolate(Kind.EXPRESSION);
                if (end < limit) {
                    char escape = at(end++);
                    if (escape == 'u' && take('{')) {
                        digits(16);
                        take('}');
                    }
                }
                return ESCAPE;
            }
            if (mode.kind == Kind.TEMPLATE && (ch == '{' || ch == '}')) {
                if (at(end + 1) == ch) {
                    end += 2;
                    continue;
                }
                if (ch == '{') {
                    if (end > start) break;
                    ++end;
                    return interpolate(Kind.FIELD);
                }
            }
            if (mode.quotes == 1 && (ch == '\n' || ch == '\r')) {
                next = mode.parent; // Recover at the next line while typing.
                if (end == start) {
                    ++end;
                    return TokenType.WHITE_SPACE;
                }
                break;
            }
            ++end;
        }
        return STRING;
    }

    private IElementType formatSpec(Mode mode) {
        if (take('{')) return interpolate(Kind.FIELD);
        if (take('}')) {
            next = mode.parent;
            return INTERPOLATION_END;
        }
        while (end < limit && at(end) != '{' && at(end) != '}') ++end;
        return FORMAT;
    }
}
