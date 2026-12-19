package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchCommand.Operation.*;

import com.intellij.execution.ExecutionException;
import com.intellij.openapi.fileEditor.OpenFileDescriptor;
import com.intellij.openapi.progress.ProgressIndicator;
import com.intellij.openapi.progress.Task;
import com.intellij.openapi.project.DumbAware;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.ui.ComboBox;
import com.intellij.openapi.vfs.LocalFileSystem;
import com.intellij.openapi.wm.ToolWindow;
import com.intellij.openapi.wm.ToolWindowFactory;
import com.intellij.ui.components.JBScrollPane;
import com.intellij.ui.components.JBTextArea;
import com.intellij.ui.content.Content;
import com.intellij.ui.content.ContentFactory;
import com.intellij.util.ui.FormBuilder;
import com.intellij.util.ui.JBUI;
import java.awt.BorderLayout;
import java.awt.GridLayout;
import java.nio.file.Files;
import java.nio.file.Path;
import javax.swing.JButton;
import javax.swing.JPanel;
import kotlin.coroutines.Continuation;

/** Load package targets only when someone opens the tool window in a trusted project. */
public final class FinchToolWindow implements ToolWindowFactory, DumbAware {
    @Override
    public Object isApplicableAsync(Project project, Continuation<? super Boolean> continuation) {
        String base = project.getBasePath();
        return base != null && Files.isRegularFile(Path.of(base, "finch.toml"));
    }

    @Override
    public void createToolWindowContent(Project project, ToolWindow toolWindow) {
        var panel = new Targets(project);
        toolWindow.getContentManager().addContent(panel.content);
        panel.refresh();
    }

    private static final class Targets {
        private final Project project;
        private final Content content;
        private final ComboBox<Object> packages = new ComboBox<>();
        private final ComboBox<FinchWorkspace.Binary> binaries = new ComboBox<>();
        private final JButton refresh = new JButton("Reload targets");
        private final JButton manifest = new JButton("Open manifest");
        private final JButton source = new JButton("Open source");
        private final JButton build = new JButton("Build");
        private final JButton check = new JButton("Check");
        private final JButton test = new JButton("Test");
        private final JButton lint = new JButton("Lint");
        private final JButton run = new JButton("Run");
        private final JButton debug = new JButton("Debug");
        private final JBTextArea status = new JBTextArea();

        Targets(Project project) {
            this.project = project;
            refresh.addActionListener(e -> refresh());
            packages.addActionListener(e -> selectPackage());
            binaries.addActionListener(e -> update());
            manifest.addActionListener(e -> open(member() == null
                    ? Path.of(project.getBasePath(), "finch.toml") : member().manifest()));
            source.addActionListener(e -> open(binary().source()));
            build.addActionListener(e -> launch(BUILD, false));
            check.addActionListener(e -> launch(CHECK, false));
            test.addActionListener(e -> launch(TEST, false));
            lint.addActionListener(e -> launch(LINT, false));
            run.addActionListener(e -> launch(RUN, false));
            debug.addActionListener(e -> launch(RUN, true));

            var buttons = new JPanel(new GridLayout(0, 2, JBUI.scale(4), JBUI.scale(4)));
            for (var button : new JButton[] {manifest, source, build, check, test, lint, run, debug}) {
                buttons.add(button);
            }
            status.setEditable(false);
            status.setLineWrap(true);
            status.setWrapStyleWord(true);
            status.setOpaque(false);
            var form = FormBuilder.createFormBuilder()
                    .addLabeledComponent("Package", packages, true)
                    .addLabeledComponent("Binary", binaries, true)
                    .addComponent(buttons, 10)
                    .addComponent(refresh)
                    .addComponent(status)
                    .getPanel();
            var pane = new JPanel(new BorderLayout());
            pane.setBorder(JBUI.Borders.empty(8));
            pane.add(form, BorderLayout.NORTH);
            content = ContentFactory.getInstance().createContent(new JBScrollPane(pane), "", false);
        }

        private FinchWorkspace.Member member() {
            return packages.getSelectedItem() instanceof FinchWorkspace.Member selected ? selected : null;
        }

        private FinchWorkspace.Binary binary() {
            return (FinchWorkspace.Binary) binaries.getSelectedItem();
        }

        private void open(Path file) {
            var selected = LocalFileSystem.getInstance().findFileByNioFile(file);
            if (selected != null) new OpenFileDescriptor(project, selected).navigate(true);
            else status.setText("Cannot find " + file + ". Reload targets after changing the package.");
        }

        private void selectPackage() {
            binaries.removeAllItems();
            if (member() != null) {
                for (var target : member().binaries()) binaries.addItem(target);
                member().binaries().stream().filter(FinchWorkspace.Binary::main).findFirst()
                        .ifPresent(binaries::setSelectedItem);
            }
            update();
        }

        private void update() {
            boolean ready = packages.getItemCount() > 0;
            packages.setEnabled(ready);
            for (var button : new JButton[] {build, check, test, lint}) button.setEnabled(ready);
            binaries.setEnabled(binary() != null);
            for (var button : new JButton[] {run, debug, source}) button.setEnabled(binary() != null);
        }

        private void launch(FinchCommand.Operation operation, boolean debugger) {
            String target = binary() != null && operation.supportsBinary() ? binary().name() : "";
            var request = new FinchCommand(operation, "finch.toml", member() == null ? "" : member().name(),
                    target, "", member() == null, false, false);
            FinchLauncher.launch(project, request, debugger);
        }

        private void refresh() {
            packages.removeAllItems();
            selectPackage();
            refresh.setEnabled(false);
            status.setText("Reading Finch targets…");
            new Task.Backgroundable(project, "Read Finch targets", true) {
                private FinchWorkspace workspace;
                private String error;

                @Override
                public void run(ProgressIndicator indicator) {
                    try {
                        Path path = FinchCommand.run("finch.toml", "").resolveManifest(project);
                        workspace = FinchWorkspace.load(FinchTools.require(FinchTools.Tool.FINCH), path, indicator);
                    } catch (ExecutionException failure) {
                        error = failure.getMessage();
                    }
                }

                @Override
                public void onFinished() {
                    if (project.isDisposed() || !content.isValid()) return;
                    refresh.setEnabled(true);
                    if (workspace == null) {
                        status.setText(error == null ? "Target discovery cancelled" : error);
                        return;
                    }
                    status.setText("");
                    if (workspace.members().size() > 1) packages.addItem("Entire workspace");
                    for (var member : workspace.members()) packages.addItem(member);
                    workspace.members().stream().filter(m -> m.name().equals(workspace.currentPackage()))
                            .findFirst().ifPresent(packages::setSelectedItem);
                    if (workspace.members().isEmpty()) status.setText("No workspace members");
                    selectPackage();
                }
            }.queue();
        }
    }
}
