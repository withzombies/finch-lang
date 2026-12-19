package org.finchlang.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.configurations.RunProfile;
import com.intellij.execution.configurations.RunProfileState;
import com.intellij.execution.configurations.RunnerSettings;
import com.intellij.execution.executors.DefaultDebugExecutor;
import com.intellij.execution.runners.AsyncProgramRunner;
import com.intellij.execution.runners.ExecutionEnvironment;
import com.intellij.execution.ui.RunContentDescriptor;
import com.intellij.openapi.fileEditor.FileDocumentManager;
import com.intellij.openapi.progress.ProgressIndicator;
import com.intellij.openapi.progress.Task;
import com.intellij.platform.dap.DapProcessStarter;
import com.intellij.platform.dap.DapStartRequest;
import com.intellij.xdebugger.XDebuggerManager;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import org.jetbrains.concurrency.AsyncPromise;
import org.jetbrains.concurrency.Promise;

/** Resolve and build off the UI thread before starting LLDB on just the selected binary. */
public final class FinchDebugRunner extends AsyncProgramRunner<RunnerSettings> {
    @Override public String getRunnerId() { return "FinchDebugRunner"; }

    @Override
    public boolean canRun(String executorId, RunProfile profile) {
        return DefaultDebugExecutor.EXECUTOR_ID.equals(executorId)
                && profile instanceof FinchRunConfiguration config
                && config.command().operation() == FinchCommand.Operation.RUN;
    }

    @Override
    protected Promise<RunContentDescriptor> execute(ExecutionEnvironment environment, RunProfileState state)
            throws ExecutionException {
        var project = environment.getProject();
        var command = ((FinchRunConfiguration) environment.getRunProfile()).command();
        Path manifest = command.resolveManifest(project);
        FileDocumentManager.getInstance().saveAllDocuments();
        var promise = new AsyncPromise<RunContentDescriptor>();
        new Task.Backgroundable(project, "Build Finch executable for debugging", true) {
            private Map<String, Object> arguments;
            private ExecutionException failure;

            @Override
            public void run(ProgressIndicator indicator) {
                try {
                    FinchDebugger.adapterCommand(manifest.getParent());
                    arguments = prepare(command, manifest, FinchTools.require(FinchTools.Tool.FINCH), indicator);
                } catch (ExecutionException error) {
                    failure = error;
                }
            }

            @Override public void onCancel() { promise.cancel(); }
            @Override public void onThrowable(Throwable error) { promise.setError(error); }

            @Override
            public void onSuccess() {
                if (project.isDisposed() || promise.isCancelled()) {
                    promise.cancel();
                    return;
                }
                if (failure != null) {
                    promise.setError(failure);
                    return;
                }
                try {
                    var starter = new DapProcessStarter(environment, environment.getExecutor(), state,
                            FinchDebugger.ID, DapStartRequest.Launch, arguments);
                    var session = XDebuggerManager.getInstance(project).newSessionBuilder(starter)
                            .environment(environment).startSession();
                    promise.setResult(session.getRunContentDescriptor());
                } catch (ExecutionException | RuntimeException error) {
                    promise.setError(error);
                }
            }
        }.queue();
        return promise;
    }

    static Map<String, Object> prepare(FinchCommand command, Path manifest, Path finch,
                                       ProgressIndicator indicator) throws ExecutionException {
        indicator.setText("Resolving Finch binary");
        var workspace = FinchWorkspace.load(finch, manifest, indicator);
        var target = workspace.select(command.packageName(), command.binary());
        indicator.setText("Building " + target.name() + " with debug information");
        var build = FinchTools.command(finch, manifest.getParent()).withParameters(
                command.buildForDebug(target).parameters(manifest));
        FinchWorkspace.capture(build, indicator, 0);
        if (!Files.isExecutable(target.executable())) {
            throw new ExecutionException("Finch build did not produce " + target.executable());
        }
        return Map.of("program", target.executable().toString(), "cwd", manifest.getParent().toString(),
                "args", command.programArguments(), "stopOnEntry", false, "disableASLR", false);
    }
}
