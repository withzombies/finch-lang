package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchTokens.*;

import com.intellij.core.CoreApplicationEnvironment;
import com.intellij.core.CoreProjectEnvironment;
import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.util.Disposer;
import com.intellij.psi.PsiFileFactory;
import com.intellij.psi.tree.IElementType;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/** Exercises the actual JetBrains lexer and PSI APIs from each installed IDE. */
public final class PluginTest {
    private PluginTest() {}

    public static void main(String[] args) throws Exception {
        var owner = Disposer.newDisposable();
        try {
            var app = new CoreApplicationEnvironment(owner);
            app.registerFileType(FinchFileType.INSTANCE, "finch");
            app.registerParserDefinition(new FinchParserDefinition());
            Project project = new CoreProjectEnvironment(owner, app).getProject();
            ApplicationManager.getApplication().runReadAction(() -> testSource(project));
            testToolSearch();
            ProjectTest.run();
            int tokens = 0;
            for (String arg : args) {
                String source = Files.readString(Path.of(arg));
                tokens += scan(source, false).size();
                ApplicationManager.getApplication().runReadAction(() -> {
                    var file = PsiFileFactory.getInstance(project).createFileFromText(
                            Path.of(arg).getFileName().toString(), FinchFileType.INSTANCE, source);
                    assert file instanceof FinchParserDefinition.SourceFile;
                    assert file.getNode().getText().equals(source) : arg;
                });
            }
            System.out.println("Finch PSI and lexer passed for " + args.length + " files and " + tokens + " tokens");
        } finally {
            Disposer.dispose(owner);
        }
    }

    private static void testSource(Project project) {
        String source = "/// docs\nfunc main() {\n /* a /* b */ c */ print(f\"{n:0{width}d}\")\n}\n";
        var file = PsiFileFactory.getInstance(project).createFileFromText("main.finch", FinchFileType.INSTANCE, source);
        assert file instanceof FinchParserDefinition.SourceFile;
        var leaf = file.findElementAt(source.indexOf("main"));
        assert leaf != null && leaf.getParent() instanceof FinchParserDefinition.Declaration;
        assert ((FinchParserDefinition.Declaration) leaf.getParent()).isMain(leaf);
        assert file.getText().equals(source);
        var tokens = scan(source, true);
        assert tokens.contains(new Lexeme(BLOCK_COMMENT, "/* a /* b */ c */"));
        assert tokens.contains(new Lexeme(NAME, "width"));
        assert tokens.contains(new Lexeme(FORMAT, "0"));
        assert tokens.stream().filter(t -> t.type == INTERPOLATION_START).count() == 2;

        String interleaved = "actor Flight { var count = 1 }\nlet actor = move\n"
                + "let x = ##\"🐦 \\##(f\"{f(42)}\")\"##\nlet y = \"\"\"\n\\(flight.read())\n\"\"\"\n"
                + "@Test func verify() { #expect(1_000.2e-4 > 0xF) }\n";
        var mix = scan(interleaved, true);
        assert mix.contains(new Lexeme(KEYWORD, "actor"));
        assert mix.contains(new Lexeme(NAME, "actor"));
        assert mix.contains(new Lexeme(NAME, "move"));
        assert mix.contains(new Lexeme(CALL, "read"));
        assert mix.contains(new Lexeme(NUMBER, "1_000.2e-4"));
        assert mix.contains(new Lexeme(NUMBER, "0xF"));
        assert mix.contains(new Lexeme(ANNOTATION, "#expect"));
        assert mix.stream().filter(t -> t.type == INTERPOLATION_END).count() == 3;
        // Every prefix is an ordinary state while editing incomplete literals.
        for (int end = 0; end < interleaved.length(); ++end) scan(interleaved.substring(0, end), false);
        scan("/* /* /* unterminated", true);
        scan("f\"{(", true);
        scan("##\"\\##", true);
    }

    private record Lexeme(IElementType type, String value) {}

    private static List<Lexeme> scan(String source, boolean restart) {
        var lexer = new FinchLexer();
        List<Lexeme> result = new ArrayList<>();
        lexer.start(source);
        int start = 0;
        while (lexer.getTokenType() != null) {
            IElementType type = lexer.getTokenType();
            int end = lexer.getTokenEnd();
            assert start == lexer.getTokenStart() && start < end && end <= source.length();
            result.add(new Lexeme(type, source.substring(start, end)));
            if (restart) {
                lexer.start(source, start, source.length(), lexer.getState());
                assert lexer.getTokenType() == type && lexer.getTokenEnd() == end;
            }
            start = end;
            lexer.advance();
        }
        assert start == source.length();
        return result;
    }

    private static void testToolSearch() throws Exception {
        Path home = Path.of(System.getProperty("user.home"));
        Path cli = Files.createDirectories(home.resolve("path with spaces")).resolve("finch");
        Path lsp = cli.resolveSibling("finch-lsp");
        for (Path tool : List.of(cli, lsp)) {
            Files.writeString(tool, "");
            if (!tool.toFile().setExecutable(true)) throw new AssertionError("test tool permission");
        }
        var environment = Map.of("FINCH_BIN", cli.toString());
        assert FinchTools.locate(FinchTools.Tool.FINCH, environment, null).equals(cli);
        assert FinchTools.locate(FinchTools.Tool.LSP, environment, null).equals(lsp);
        assert FinchTools.locate(FinchTools.Tool.FINCH, Map.of("PATH", cli.getParent().toString()), null).equals(cli);
        assert FinchTools.locate(FinchTools.Tool.FINCH, Map.of("FINCH_BIN", "./finch"), null) == null;
        assert FinchTools.locate(FinchTools.Tool.FINCH, Map.of("PATH", "."), null) == null;
    }
}
