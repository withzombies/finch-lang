package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchTokens.*;

import com.intellij.codeInsight.editorActions.SimpleTokenSetQuoteHandler;
import com.intellij.lang.BracePair;
import com.intellij.lang.Commenter;
import com.intellij.lang.PairedBraceMatcher;
import com.intellij.lang.folding.FoldingBuilderEx;
import com.intellij.lang.folding.FoldingDescriptor;
import com.intellij.openapi.editor.Document;
import com.intellij.openapi.editor.highlighter.HighlighterIterator;
import com.intellij.openapi.project.DumbAware;
import com.intellij.psi.PsiElement;
import com.intellij.psi.PsiFile;
import com.intellij.psi.PsiRecursiveElementWalkingVisitor;
import com.intellij.psi.tree.IElementType;
import java.util.ArrayList;

public final class FinchEditing implements Commenter, PairedBraceMatcher, DumbAware {
    private static final BracePair[] PAIRS = {
        new BracePair(LEFT_PAREN, RIGHT_PAREN, false),
        new BracePair(LEFT_BRACKET, RIGHT_BRACKET, false),
        new BracePair(LEFT_BRACE, RIGHT_BRACE, true),
        new BracePair(INTERPOLATION_START, INTERPOLATION_END, false)
    };

    @Override public String getLineCommentPrefix() { return "//"; }
    @Override public String getBlockCommentPrefix() { return "/*"; }
    @Override public String getBlockCommentSuffix() { return "*/"; }
    @Override public String getCommentedBlockCommentPrefix() { return null; }
    @Override public String getCommentedBlockCommentSuffix() { return null; }
    @Override public BracePair[] getPairs() { return PAIRS; }
    @Override public int getCodeConstructStart(PsiFile file, int offset) { return offset; }

    @Override
    public boolean isPairedBracesAllowedBeforeType(IElementType left, IElementType next) {
        return left != INTERPOLATION_START && (next == null || next == com.intellij.psi.TokenType.WHITE_SPACE
                || next == COMMA || next == RIGHT_PAREN || next == RIGHT_BRACE || next == RIGHT_BRACKET
                || next == INTERPOLATION_END || COMMENTS.contains(next));
    }

    public static final class Quotes extends SimpleTokenSetQuoteHandler {
        public Quotes() { super(STRINGS); }

        @Override public boolean isClosingQuote(HighlighterIterator iterator, int offset) {
            return iterator.getTokenType() == QUOTE_CLOSE && iterator.getStart() == offset;
        }

        @Override public boolean isOpeningQuote(HighlighterIterator iterator, int offset) {
            return iterator.getTokenType() == QUOTE_OPEN && iterator.getEnd() == offset + 1;
        }
    }

    public static final class Folding extends FoldingBuilderEx implements DumbAware {
        @Override
        public FoldingDescriptor[] buildFoldRegions(PsiElement root, Document document, boolean quick) {
            var folds = new ArrayList<FoldingDescriptor>();
            root.accept(new PsiRecursiveElementWalkingVisitor() {
                @Override
                public void visitElement(PsiElement element) {
                    var node = element.getNode();
                    if (node != null && node.getElementType() == BLOCK
                            && node.getLastChildNode().getElementType() == RIGHT_BRACE) {
                        var range = node.getTextRange();
                        if (document.getLineNumber(range.getStartOffset())
                                < document.getLineNumber(range.getEndOffset())) {
                            folds.add(new FoldingDescriptor(node, range));
                        }
                    }
                    super.visitElement(element);
                }
            });
            return folds.toArray(FoldingDescriptor[]::new);
        }

        @Override public String getPlaceholderText(com.intellij.lang.ASTNode node) { return "{…}"; }
        @Override public boolean isCollapsedByDefault(com.intellij.lang.ASTNode node) { return false; }
    }
}
