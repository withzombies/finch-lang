package org.finchlang.jetbrains;

import com.intellij.psi.tree.IElementType;
import com.intellij.psi.tree.TokenSet;

/** Lexer tokens and the small structural tree used by editor actions. */
final class FinchTokens {
    private FinchTokens() {}

    private static IElementType token(String name) {
        return new IElementType(name, FinchLanguage.INSTANCE);
    }

    static final IElementType KEYWORD = token("KEYWORD");
    static final IElementType NAME = token("NAME");
    static final IElementType TYPE = token("TYPE");
    static final IElementType CALL = token("CALL");
    static final IElementType NUMBER = token("NUMBER");
    static final IElementType OPERATOR = token("OPERATOR");
    static final IElementType ANNOTATION = token("ANNOTATION");
    static final IElementType COMMENT = token("COMMENT");
    static final IElementType BLOCK_COMMENT = token("BLOCK_COMMENT");
    static final IElementType DOC = token("DOC");
    static final IElementType QUOTE_OPEN = token("QUOTE_OPEN");
    static final IElementType QUOTE_CLOSE = token("QUOTE_CLOSE");
    static final IElementType STRING = token("STRING");
    static final IElementType ESCAPE = token("ESCAPE");
    static final IElementType FORMAT = token("FORMAT");
    static final IElementType INTERPOLATION_START = token("INTERPOLATION_START");
    static final IElementType INTERPOLATION_END = token("INTERPOLATION_END");
    static final IElementType LEFT_BRACE = token("LEFT_BRACE");
    static final IElementType RIGHT_BRACE = token("RIGHT_BRACE");
    static final IElementType LEFT_BRACKET = token("LEFT_BRACKET");
    static final IElementType RIGHT_BRACKET = token("RIGHT_BRACKET");
    static final IElementType LEFT_PAREN = token("LEFT_PAREN");
    static final IElementType RIGHT_PAREN = token("RIGHT_PAREN");
    static final IElementType COMMA = token("COMMA");
    static final IElementType DOT = token("DOT");

    static final IElementType DECLARATION = token("DECLARATION");
    static final IElementType BLOCK = token("BLOCK");
    static final TokenSet COMMENTS = TokenSet.create(COMMENT, BLOCK_COMMENT, DOC);
    static final TokenSet STRINGS = TokenSet.create(QUOTE_OPEN, STRING, QUOTE_CLOSE, ESCAPE, FORMAT);
    static final TokenSet NAMES = TokenSet.create(NAME, TYPE, CALL);
}
