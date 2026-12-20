package org.finchlang.jetbrains;

import com.intellij.execution.RunManager;
import com.intellij.execution.RunnerAndConfigurationSettings;
import com.intellij.execution.executors.DefaultDebugExecutor;
import com.intellij.execution.executors.DefaultRunExecutor;
import com.intellij.execution.runners.ProgramRunner;
import com.intellij.ide.trustedProjects.TrustedProjects;
import com.intellij.lang.LanguageParserDefinitions;
import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.application.ApplicationStarter;
import com.intellij.openapi.application.ReadAction;
import com.intellij.openapi.fileEditor.FileEditorManager;
import com.intellij.openapi.fileTypes.FileTypeManager;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.project.ex.ProjectManagerEx;
import com.intellij.openapi.vfs.LocalFileSystem;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.lsp.api.LspClientManager;
import com.intellij.platform.lsp.api.LspServerState;
import com.intellij.projectImport.ProjectOpenProcessor;
import com.intellij.psi.PsiManager;
import java.nio.file.Path;
import java.util.List;
import java.util.function.BooleanSupplier;
import kotlin.coroutines.EmptyCoroutineContext;
import kotlinx.coroutines.BuildersKt;
import org.eclipse.lsp4j.DefinitionParams;
import org.eclipse.lsp4j.InlayHintKind;
import org.eclipse.lsp4j.InlayHintParams;
import org.eclipse.lsp4j.Position;
import org.eclipse.lsp4j.Range;
import org.eclipse.lsp4j.ReferenceContext;
import org.eclipse.lsp4j.ReferenceParams;
import org.jdom.Element;

/** This starter is compiled into the temporary test plugin only. */
@SuppressWarnings("deprecation")
public final class FinchSmoke implements ApplicationStarter {
    @Override public int getRequiredModality() { return NOT_IN_EDT; }
    @Override public boolean isHeadless() { return true; }

    @Override
    public void main(List<String> args) {
        int result = 1;
        try {
            // Refuse to alter trust settings outside the integration test sandbox.
            Path home = Path.of(System.getProperty("user.home")).toRealPath();
            Path root = Path.of("Finch app").toRealPath();
            check(home.getParent().equals(root.getParent())
                    && home.getParent().getFileName().toString().startsWith("finch-jetbrains-")
                    && Path.of(System.getProperty("idea.config.path")).getParent().equals(root.getParent()),
                    "expected temporary IDE and project paths");
            var fs = LocalFileSystem.getInstance();
            var manifest = fs.refreshAndFindFileByNioFile(root.resolve("finch.toml"));
            var source = fs.refreshAndFindFileByNioFile(root.resolve("app/src/main.finch"));
            var counter = fs.refreshAndFindFileByNioFile(root.resolve("app/src/counter.finch"));
            var project = open(root, manifest);
            try {
                testSource(project, source);
                var named = fs.refreshAndFindFileByNioFile(root.resolve("app/src/bin/tweet.finch"));
                ReadAction.run(() -> {
                    var file = PsiManager.getInstance(project).findFile(named);
                    check(FinchCommand.run("app/finch.toml", "tweet").equals(FinchRunProducer.commandFor(file)),
                            "named binary");
                });
                testLsp(project, source, counter);
                PanelTest.run(project);
                DebugTest.run(project, runSettings(project), manifest, counter);
            } finally {
                LspClientManager.getInstance(project).stopClients(FinchLsp.class);
                onUi(() -> {
                    var editors = FileEditorManager.getInstance(project);
                    editors.closeFile(source);
                    editors.closeFile(counter);
                    ProjectManagerEx.getInstanceEx().forceCloseProject(project);
                });
            }
            System.out.println("Finch integration passed");
            result = 0;
        } catch (Throwable error) {
            error.printStackTrace();
        }
        System.exit(result);
    }

    private static Project open(Path root, VirtualFile manifest) throws Exception {
        var opener = ProjectOpenProcessor.EXTENSION_POINT_NAME.findExtensionOrFail(FinchProjectOpenProcessor.class);
        check(opener.canOpenProject(manifest) && opener.canOpenProject(manifest.getParent())
                && ProjectOpenProcessor.getImportProvider(manifest) == opener, "Finch project opener");
        TrustedProjects.setProjectTrusted(root, true);
        var options = new ProjectOpenProcessor.ProjectOpenOptions() {
            @Override public boolean getForceOpenInNewFrame() { return true; }
            @Override public Project getProjectToClose() { return null; }
        };
        Project project = BuildersKt.runBlocking(EmptyCoroutineContext.INSTANCE,
                (scope, continuation) -> opener.openProjectAsync(manifest, options, continuation));
        check(project != null && root.equals(Path.of(project.getBasePath())), "project root");
        return project;
    }

    private static void testSource(Project project, VirtualFile source) {
        ReadAction.run(() -> {
            var type = FileTypeManager.getInstance().getFileTypeByExtension("finch");
            check(type == FinchFileType.INSTANCE, "file association");
            var parser = LanguageParserDefinitions.INSTANCE.forLanguage(FinchLanguage.INSTANCE);
            check(parser instanceof FinchParserDefinition, "parser");
            var file = PsiManager.getInstance(project).findFile(source);
            check(file instanceof FinchParserDefinition.SourceFile, "source PSI");
            var declaration = (FinchParserDefinition.Declaration) file.getFirstChild();
            var leaf = declaration.getLastChild();
            check(declaration.isMain(leaf) && new FinchRunMarker().getInfo(leaf) != null, "gutter");
            check(FinchCommand.run("app/finch.toml", "").equals(FinchRunProducer.commandFor(leaf)), "binary target");
        });
        System.out.println("Finch project, language, PSI and entry point passed");
    }

    private static void testLsp(Project project, VirtualFile source, VirtualFile counter) throws Exception {
        var clients = LspClientManager.getInstance(project);
        onUi(() -> {
            var editor = FileEditorManager.getInstance(project);
            editor.openFile(source, true);
            editor.openFile(counter, true);
        });
        await("finch-lsp startup", () -> clients.getClients(FinchLsp.class).stream()
                .anyMatch(c -> c.getState() == LspServerState.Running));
        var server = clients.getClients(FinchLsp.class).stream()
                .filter(c -> c.getState() == LspServerState.Running).findFirst().orElseThrow();
        var definition = new DefinitionParams(server.getDocumentIdentifier(source), new Position(1, 17));
        var locations = server.sendRequestSync(5000, peer -> peer.getTextDocumentService().definition(definition));
        check(locations != null && locations.isLeft() && locations.getLeft().stream()
                .anyMatch(l -> l.getUri().endsWith("/counter.finch") && l.getRange().getStart().getLine() == 0),
                "go to definition");
        var range = new Range(new Position(0, 0), new Position(4, 0));
        var params = new InlayHintParams(server.getDocumentIdentifier(source), range);
        var hints = server.sendRequestSync(5000, peer -> peer.getTextDocumentService().inlayHint(params));
        check(hints != null && hints.size() == 1
                && hints.get(0).getPosition().equals(new Position(1, 13))
                && hints.get(0).getKind() == InlayHintKind.Type
                && ": Int".equals(hints.get(0).getLabel().getLeft()),
                "type hint for count inferred from score in counter.finch");
        System.out.println("Finch platform LSP inferred count from a cross-file call");
        var usage = new ReferenceParams(server.getDocumentIdentifier(counter), new Position(0, 6),
                new ReferenceContext(true));
        var uses = server.sendRequestSync(5000, peer -> peer.getTextDocumentService().references(usage));
        check(uses.stream().anyMatch(l -> l.getUri().endsWith("/main.finch") && l.getRange().getStart().getLine() == 1),
                "cross-file references");
        System.out.println("Finch platform LSP resolved the definition and cross-file call to score");
    }

    private static RunnerAndConfigurationSettings runSettings(Project project) {
        var settings = RunManager.getInstance(project).createConfiguration("Robin", FinchConfigurationType.factory());
        var config = (FinchRunConfiguration) settings.getConfiguration();
        var command = new FinchCommand(FinchCommand.Operation.RUN, "finch.toml", "robin", "robin",
                "\"hello world\"", false, true, false);
        config.configure(command);
        Element xml = new Element("configuration");
        config.writeExternal(xml);
        config.configure(FinchCommand.run("app/finch.toml", ""));
        config.readExternal(xml);
        check(command.equals(config.command()), "Run configuration persistence");
        check(ProgramRunner.getRunner(DefaultRunExecutor.EXECUTOR_ID, config) != null, "Run runner");
        check(ProgramRunner.getRunner(DefaultDebugExecutor.EXECUTOR_ID, config) instanceof FinchDebugRunner,
                "Debug runner");
        return settings;
    }

    static void check(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    static void onUi(Runnable action) { ApplicationManager.getApplication().invokeAndWait(action); }

    static void await(String message, BooleanSupplier ready) throws InterruptedException {
        long deadline = System.nanoTime() + 15_000_000_000L;
        while (!ready.getAsBoolean()) {
            if (System.nanoTime() > deadline) throw new AssertionError("Timeout waiting for " + message);
            Thread.sleep(50);
        }
    }
}
