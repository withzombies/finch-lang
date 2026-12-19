package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchTokens.*;

import com.intellij.extapi.psi.ASTWrapperPsiElement;
import com.intellij.extapi.psi.PsiFileBase;
import com.intellij.lang.ASTNode;
import com.intellij.lang.ParserDefinition;
import com.intellij.lang.PsiBuilder;
import com.intellij.lang.PsiParser;
import com.intellij.openapi.fileTypes.FileType;
import com.intellij.openapi.project.Project;
import com.intellij.psi.FileViewProvider;
import com.intellij.psi.PsiElement;
import com.intellij.psi.PsiFile;
import com.intellij.psi.tree.IFileElementType;
import com.intellij.psi.tree.TokenSet;
import java.util.ArrayDeque;
import java.util.Set;

/**
 * Structural PSI for editor features. Declarations and blocks stay usable in
 * incomplete code. The compiler owns syntax errors and symbol resolution.
 */
@SuppressWarnings("serial")
public final class FinchParserDefinition implements ParserDefinition {
    private static final IFileElementType FILE = new IFileElementType(FinchLanguage.INSTANCE);
    private static final Set<String> NAMED = Set.of(
        "func", "struct", "class", "actor", "enum", "trait", "associatedtype",
        "typealias", "import", "let", "var"
    );

    @Override public FinchLexer createLexer(Project project) { return new FinchLexer(); }
    @Override public IFileElementType getFileNodeType() { return FILE; }
    @Override public TokenSet getCommentTokens() { return COMMENTS; }
    @Override public TokenSet getStringLiteralElements() { return STRINGS; }

    @Override
    public PsiParser createParser(Project project) {
        return (root, builder) -> {
            PsiBuilder.Marker file = builder.mark();
            ArrayDeque<PsiBuilder.Marker> blocks = new ArrayDeque<>();
            while (!builder.eof()) {
                var type = builder.getTokenType();
                if (type == KEYWORD && NAMED.contains(builder.getTokenText())
                        && NAMES.contains(builder.lookAhead(1))) {
                    PsiBuilder.Marker header = builder.mark();
                    builder.advanceLexer();
                    builder.advanceLexer();
                    header.done(DECLARATION);
                } else {
                    if (type == LEFT_BRACE) blocks.push(builder.mark());
                    builder.advanceLexer();
                    if (type == RIGHT_BRACE && !blocks.isEmpty()) blocks.pop().done(BLOCK);
                }
            }
            while (!blocks.isEmpty()) blocks.pop().done(BLOCK);
            file.done(root);
            return builder.getTreeBuilt();
        };
    }

    @Override
    public PsiElement createElement(ASTNode node) {
        return node.getElementType() == DECLARATION ? new Declaration(node) : new ASTWrapperPsiElement(node);
    }

    @Override public PsiFile createFile(FileViewProvider provider) { return new SourceFile(provider); }

    public static final class SourceFile extends PsiFileBase {
        SourceFile(FileViewProvider provider) { super(provider, FinchLanguage.INSTANCE); }
        @Override public FileType getFileType() { return FinchFileType.INSTANCE; }
        @Override public String toString() { return "Finch file: " + getName(); }
    }

    public static final class Declaration extends ASTWrapperPsiElement {
        Declaration(ASTNode node) { super(node); }

        boolean isMain(PsiElement leaf) {
            return leaf.getNode() == getNode().findChildByType(NAMES)
                    && "main".equals(leaf.getText()) && "func".equals(getFirstChild().getText())
                    && getParent() instanceof SourceFile;
        }
    }
}
