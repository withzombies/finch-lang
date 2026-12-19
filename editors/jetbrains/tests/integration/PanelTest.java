package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchSmoke.*;

import com.intellij.execution.ExecutionListener;
import com.intellij.execution.ExecutionManager;
import com.intellij.execution.process.ProcessHandler;
import com.intellij.execution.runners.ExecutionEnvironment;
import com.intellij.openapi.actionSystem.ActionManager;
import com.intellij.openapi.actionSystem.ActionUiKind;
import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.actionSystem.impl.SimpleDataContext;
import com.intellij.openapi.application.ReadAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.wm.ToolWindowAnchor;
import com.intellij.openapi.wm.ToolWindowEP;
import com.intellij.openapi.wm.ToolWindowManager;
import java.awt.Container;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import javax.swing.JButton;
import javax.swing.JComboBox;
import kotlin.coroutines.EmptyCoroutineContext;
import kotlinx.coroutines.BuildersKt;

/** The headless window manager supplies the container. The controls and process launches are real. */
@SuppressWarnings("deprecation")
final class PanelTest {
    private PanelTest() {}

    static void run(Project project) throws Exception {
        var window = ToolWindowEP.EP_NAME.findFirstSafe(ep -> "Finch".equals(ep.id));
        check(window != null, "tool window registration");
        var factory = (FinchToolWindow) window.getToolWindowFactory(window.getPluginDescriptor());
        Boolean active = BuildersKt.runBlocking(EmptyCoroutineContext.INSTANCE,
                (scope, continuation) -> factory.isApplicableAsync(project, continuation));
        check(active, "Finch tool window availability");
        var panel = new AtomicReference<Container>();
        onUi(() -> {
            var windows = ToolWindowManager.getInstance(project);
            var tool = windows.registerToolWindow("Finch panel", false, ToolWindowAnchor.RIGHT);
            factory.createToolWindowContent(project, tool);
            panel.set(tool.getContentManager().getContents()[0].getComponent());
        });
        var finished = new LinkedBlockingQueue<String>();
        var connection = project.getMessageBus().connect();
        connection.subscribe(ExecutionManager.EXECUTION_TOPIC, new ExecutionListener() {
            @Override
            public void processTerminated(String id, ExecutionEnvironment env, ProcessHandler handler, int code) {
                if (env.getRunProfile() instanceof FinchRunConfiguration config) {
                    var cmd = config.command();
                    String scope = cmd.workspace() ? "all" : cmd.packageName() + "/" + cmd.binary();
                    finished.add(cmd.operation().verb() + " " + scope + "=" + code);
                }
            }

            @Override
            public void processNotStarted(String id, ExecutionEnvironment env, Throwable error) {
                if (env.getRunProfile() instanceof FinchRunConfiguration) finished.add("Failed " + error);
            }
        });
        try {
            var build = ActionManager.getInstance().getAction("Finch.Build");
            check(build instanceof FinchBuildAction, "build menu entry");
            var command = AnActionEvent.createEvent(build, SimpleDataContext.getProjectContext(project),
                    build.getTemplatePresentation().clone(), "BuildMenu", ActionUiKind.MAIN_MENU, null);
            ReadAction.run(() -> build.update(command));
            check(command.getPresentation().isEnabledAndVisible(), "Build Finch Project availability");
            onUi(() -> build.actionPerformed(command));
            check("build all=0".equals(finished.poll(20, TimeUnit.SECONDS)), "Build Finch Project");
            for (String label : List.of("Check", "Build", "Test", "Lint", "Run")) {
                if ("Run".equals(label)) {
                    onUi(() -> {
                        check(select(panel.get(), FinchWorkspace.Member.class, "robin"), "package selector");
                        check(select(panel.get(), FinchWorkspace.Binary.class, "tweet"), "binary selector");
                    });
                }
                var clicked = new AtomicBoolean();
                await(label + " availability", () -> {
                    onUi(() -> {
                        var action = button(panel.get(), label);
                        if (action != null && action.isEnabled()) {
                            action.doClick();
                            clicked.set(true);
                        }
                    });
                    return clicked.get();
                });
                String event = finished.poll(20, TimeUnit.SECONDS);
                String expected = label.equals("Run") ? "robin/tweet" : "all";
                check((label.toLowerCase(Locale.ROOT) + " " + expected + "=0").equals(event), label + " result " + event);
            }
            var terminal = new FinchCommand(FinchCommand.Operation.RUN, "finch.toml", "robin", "tweet",
                    "", false, false, true);
            onUi(() -> FinchLauncher.launch(project, terminal, false));
            check("run robin/tweet=0".equals(finished.poll(20, TimeUnit.SECONDS)), "terminal mode");
        } finally {
            connection.disconnect();
        }
        System.out.println("Finch Build menu, workspace actions, named binary and terminal Run passed");
    }

    private static boolean select(Container panel, Class<?> kind, String name) {
        for (var child : panel.getComponents()) {
            if (child instanceof JComboBox<?> box) {
                for (int i = 0; i < box.getItemCount(); ++i) {
                    Object item = box.getItemAt(i);
                    if (kind.isInstance(item) && name.equals(item.toString())) {
                        box.setSelectedIndex(i);
                        return true;
                    }
                }
            }
            if (child instanceof Container nested && select(nested, kind, name)) return true;
        }
        return false;
    }

    private static JButton button(Container parent, String label) {
        for (var child : parent.getComponents()) {
            if (child instanceof JButton button && label.equals(button.getText())) return button;
            if (child instanceof Container container) {
                JButton found = button(container, label);
                if (found != null) return found;
            }
        }
        return null;
    }
}
