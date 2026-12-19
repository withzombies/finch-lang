package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchSmoke.*;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.RunnerAndConfigurationSettings;
import com.intellij.openapi.progress.EmptyProgressIndicator;
import com.intellij.openapi.progress.ProcessCanceledException;
import com.intellij.execution.executors.DefaultDebugExecutor;
import com.intellij.execution.runners.ExecutionEnvironmentBuilder;
import com.intellij.execution.runners.ProgramRunner;
import com.intellij.execution.ui.RunContentDescriptor;
import com.intellij.openapi.application.ReadAction;
import com.intellij.openapi.application.WriteAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.xdebugger.XDebugSession;
import com.intellij.xdebugger.XDebuggerManager;
import com.intellij.xdebugger.breakpoints.XBreakpointType;
import com.intellij.xdebugger.evaluation.XDebuggerEvaluator;
import com.intellij.xdebugger.frame.XFullValueEvaluator;
import com.intellij.xdebugger.frame.XValue;
import com.intellij.xdebugger.frame.XValueNode;
import com.intellij.xdebugger.frame.XValuePlace;
import com.intellij.xdebugger.frame.presentation.XValuePresentation;
import com.intellij.xdebugger.impl.ui.tree.nodes.XValuePresentationUtil;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import javax.swing.Icon;

/** Start through the IDE, then ask its debugger about a real stopped Finch process. */
@SuppressWarnings("deprecation")
final class DebugTest {
    private DebugTest() {}

    static void run(Project project, RunnerAndConfigurationSettings settings, VirtualFile manifest,
                    VirtualFile counter) throws Exception {
        var manager = XDebuggerManager.getInstance(project);
        var bp = XBreakpointType.EXTENSION_POINT_NAME.findExtensionOrFail(FinchLineBreakpoint.class);
        ReadAction.run(() -> check(bp.canPutAt(counter, 1, project)
                && !bp.canPutAt(manifest, 1, project), "breakpoint file selection"));
        var ready = new CompletableFuture<RunContentDescriptor>();
        onUi(() -> {
            WriteAction.run(() -> manager.getBreakpointManager().addLineBreakpoint(bp,
                    counter.getUrl(), 1, bp.createBreakpointProperties(counter, 1)));
            try {
                var env = ExecutionEnvironmentBuilder.create(DefaultDebugExecutor.getDebugExecutorInstance(),
                        settings).build(new ProgramRunner.Callback() {
                    @Override public void processStarted(RunContentDescriptor descriptor) { ready.complete(descriptor); }
                    @Override public void processNotStarted(Throwable error) { ready.completeExceptionally(error); }
                });
                env.getRunner().execute(env);
            } catch (Exception error) {
                ready.completeExceptionally(error);
            }
        });
        var descriptor = ready.get(30, TimeUnit.SECONDS);
        await("Finch breakpoint", () -> stoppedAt(manager.getCurrentSession(), counter, 1));
        var session = manager.getCurrentSession();
        try {
            onUi(() -> session.stepOver(false));
            await("step over", () -> stoppedAt(session, counter, 2));
            var value = new Value();
            onUi(() -> session.getCurrentStackFrame().getEvaluator().evaluate(
                    "sum", value, session.getCurrentPosition()));
            String result = value.get(5, TimeUnit.SECONDS);
            check("42".equals(result), "expected sum = 42, got " + result);
            onUi(session::resume);
            check(descriptor.getProcessHandler().waitFor(5000), "debugger termination");
        } finally {
            if (!descriptor.getProcessHandler().isProcessTerminated()) onUi(session::stop);
        }
        System.out.println("Finch debugger hit counter.finch:2, stepped to line 3 and read sum = 42");
        checkFailedBuild(manifest.toNioPath(), counter.toNioPath());
    }

    private static void checkFailedBuild(Path manifest, Path counter) throws Exception {
        var finch = FinchTools.require(FinchTools.Tool.FINCH);
        var command = new FinchCommand(FinchCommand.Operation.RUN, "finch.toml", "robin", "robin", "",
                false, false, false);
        var cancelled = new EmptyProgressIndicator();
        cancelled.cancel();
        try {
            FinchDebugRunner.prepare(command, manifest, finch, cancelled);
            throw new AssertionError("cancelled target selection proceeded");
        } catch (ProcessCanceledException expected) {
            // Cancellation must propagate without starting a debugger.
        }

        // A good binary exists from the previous launch. Do not debug it after a compiler error.
        String valid = Files.readString(counter);
        try {
            Files.writeString(counter, valid.replace("a + b", "a + unknown"));
            FinchDebugRunner.prepare(command, manifest, finch, new EmptyProgressIndicator());
            throw new AssertionError("launched stale binary after compile failure");
        } catch (ExecutionException error) {
            boolean linked = error.getMessage().lines().map(line -> FinchProblemFilter.parse(manifest.getParent(), line))
                    .anyMatch(at -> at != null && counter.equals(at.file()) && at.line() == 1);
            check(linked, "missing compiler error link " + error.getMessage());
        } finally {
            Files.writeString(counter, valid);
        }
    }

    private static boolean stoppedAt(XDebugSession session, VirtualFile file, int line) {
        if (session == null || !session.isSuspended() || session.getCurrentStackFrame() == null) return false;
        var position = session.getCurrentPosition();
        return position != null && file.equals(position.getFile()) && position.getLine() == line;
    }

    private static final class Value extends CompletableFuture<String>
            implements XDebuggerEvaluator.XEvaluationCallback, XValueNode {
        @Override public void evaluated(XValue value) { value.computePresentation(this, XValuePlace.TREE); }
        @Override public void errorOccurred(String error) { completeExceptionally(new AssertionError(error)); }
        @Override public boolean isObsolete() { return isDone(); }
        @Override public void setFullValueEvaluator(XFullValueEvaluator evaluator) {}

        @Override
        public void setPresentation(Icon icon, String type, String text, boolean children) { complete(text); }

        @Override
        public void setPresentation(Icon icon, XValuePresentation value, boolean children) {
            complete(XValuePresentationUtil.computeValueText(value));
        }
    }
}
