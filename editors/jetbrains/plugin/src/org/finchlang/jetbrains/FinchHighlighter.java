package org.finchlang.jetbrains;

import com.intellij.lexer.Lexer;
import com.intellij.openapi.editor.DefaultLanguageHighlighterColors;
import com.intellij.openapi.editor.colors.TextAttributesKey;
import com.intellij.openapi.fileTypes.SyntaxHighlighter;
import com.intellij.openapi.fileTypes.SyntaxHighlighterBase;
import com.intellij.openapi.fileTypes.SyntaxHighlighterFactory;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.psi.tree.IElementType;
import java.util.HashMap;
import java.util.Map;

/** Follow the active IDE color scheme, including custom accessibility themes. */
public final class FinchHighlighter extends SyntaxHighlighterBase {
    private static final Map<IElementType, TextAttributesKey> COLORS = new HashMap<>();

    static {
        fillMap(COLORS, DefaultLanguageHighlighterColors.KEYWORD, FinchTokens.KEYWORD);
        fillMap(COLORS, DefaultLanguageHighlighterColors.NUMBER, FinchTokens.NUMBER);
        fillMap(COLORS, DefaultLanguageHighlighterColors.CLASS_NAME, FinchTokens.TYPE);
        fillMap(COLORS, DefaultLanguageHighlighterColors.FUNCTION_CALL, FinchTokens.CALL);
        fillMap(COLORS, DefaultLanguageHighlighterColors.METADATA, FinchTokens.ANNOTATION);
        fillMap(COLORS, DefaultLanguageHighlighterColors.STRING,
                FinchTokens.QUOTE_OPEN, FinchTokens.STRING, FinchTokens.QUOTE_CLOSE);
        fillMap(COLORS, DefaultLanguageHighlighterColors.VALID_STRING_ESCAPE,
                FinchTokens.ESCAPE, FinchTokens.FORMAT,
                FinchTokens.INTERPOLATION_START, FinchTokens.INTERPOLATION_END);
        fillMap(COLORS, DefaultLanguageHighlighterColors.LINE_COMMENT, FinchTokens.COMMENT);
        fillMap(COLORS, DefaultLanguageHighlighterColors.BLOCK_COMMENT, FinchTokens.BLOCK_COMMENT);
        fillMap(COLORS, DefaultLanguageHighlighterColors.DOC_COMMENT, FinchTokens.DOC);
        fillMap(COLORS, DefaultLanguageHighlighterColors.OPERATION_SIGN, FinchTokens.OPERATOR);
        fillMap(COLORS, DefaultLanguageHighlighterColors.COMMA, FinchTokens.COMMA);
        fillMap(COLORS, DefaultLanguageHighlighterColors.DOT, FinchTokens.DOT);
        fillMap(COLORS, DefaultLanguageHighlighterColors.BRACES, FinchTokens.LEFT_BRACE, FinchTokens.RIGHT_BRACE);
        fillMap(COLORS, DefaultLanguageHighlighterColors.BRACKETS, FinchTokens.LEFT_BRACKET, FinchTokens.RIGHT_BRACKET);
        fillMap(COLORS, DefaultLanguageHighlighterColors.PARENTHESES, FinchTokens.LEFT_PAREN, FinchTokens.RIGHT_PAREN);
    }

    @Override public Lexer getHighlightingLexer() { return new FinchLexer(); }

    @Override
    public TextAttributesKey[] getTokenHighlights(IElementType type) {
        return pack(COLORS.get(type));
    }

    public static final class Factory extends SyntaxHighlighterFactory {
        @Override
        public SyntaxHighlighter getSyntaxHighlighter(Project project, VirtualFile file) {
            return new FinchHighlighter();
        }
    }
}
