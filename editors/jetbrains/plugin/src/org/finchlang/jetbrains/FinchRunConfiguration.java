package org.finchlang.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.Executor;
import com.intellij.execution.configurations.CommandLineState;
import com.intellij.execution.configurations.ConfigurationFactory;
import com.intellij.execution.configurations.PtyCommandLine;
import com.intellij.execution.configurations.RunConfigurationBase;
import com.intellij.execution.configurations.RunConfigurationOptions;
import com.intellij.execution.configurations.RunProfileState;
import com.intellij.execution.configurations.RuntimeConfigurationError;
import com.intellij.execution.executors.DefaultDebugExecutor;
import com.intellij.execution.process.KillableColoredProcessHandler;
import com.intellij.execution.process.KillableProcessHandler;
import com.intellij.execution.process.ProcessHandler;
import com.intellij.execution.process.ProcessTerminatedListener;
import com.intellij.execution.runners.ExecutionEnvironment;
import com.intellij.execution.ui.ConsoleView;
import com.intellij.openapi.options.SettingsEditor;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.util.InvalidDataException;
import com.intellij.terminal.TerminalExecutionConsoleBuilder;
import java.nio.file.Path;
import org.jdom.Element;

@SuppressWarnings("serial")
public final class FinchRunConfiguration extends RunConfigurationBase<RunConfigurationOptions> {
    private FinchCommand command = FinchCommand.run("finch.toml", "");

    FinchRunConfiguration(Project project, ConfigurationFactory factory) {
        super(project, factory, "Finch");
    }

    FinchCommand command() { return command; }

    void configure(FinchCommand value) { command = value; }

    @Override
    public SettingsEditor<FinchRunConfiguration> getConfigurationEditor() {
        return new FinchSettingsEditor();
    }

    @Override
    public void checkConfiguration() throws RuntimeConfigurationError {
        String message = command.validate();
        if (message != null) throw new RuntimeConfigurationError(message);
    }

    @Override
    public RunProfileState getState(Executor executor, ExecutionEnvironment environment) throws ExecutionException {
        FinchCommand snapshot = command;
        Path manifest = snapshot.resolveManifest(getProject());
        if (DefaultDebugExecutor.EXECUTOR_ID.equals(executor.getId())) {
            // Debug builds and launches via DAP. Running "finch run" as well
            // would execute the program twice and debug the wrong process.
            return (unusedExecutor, unusedRunner) -> null;
        }
        Path directory = manifest.getParent();
        var invocation = FinchTools.command(FinchTools.require(FinchTools.Tool.FINCH), directory)
                .withParameters(snapshot.parameters(manifest));
        var state = new CommandLineState(environment) {
            @Override
            protected ProcessHandler startProcess() throws ExecutionException {
                ProcessHandler handler = snapshot.terminal()
                        ? new KillableProcessHandler(new PtyCommandLine(invocation).withConsoleMode(false))
                        : new KillableColoredProcessHandler(invocation);
                ProcessTerminatedListener.attach(handler, getProject());
                return handler;
            }

            @Override
            protected ConsoleView createConsole(Executor selected) throws ExecutionException {
                if (snapshot.terminal()) return new TerminalExecutionConsoleBuilder(getProject()).build();
                return super.createConsole(selected);
            }
        };
        state.addConsoleFilters(new FinchProblemFilter(getProject(), directory));
        return state;
    }

    @Override
    public void writeExternal(Element element) {
        super.writeExternal(element);
        element.addContent(new Element("finch")
                .setAttribute("command", command.operation().name())
                .setAttribute("manifest", command.manifest())
                .setAttribute("package", command.packageName())
                .setAttribute("binary", command.binary())
                .setAttribute("arguments", command.arguments())
                .setAttribute("workspace", Boolean.toString(command.workspace()))
                .setAttribute("release", Boolean.toString(command.release()))
                .setAttribute("terminal", Boolean.toString(command.terminal())));
    }

    @Override
    public void readExternal(Element element) throws InvalidDataException {
        super.readExternal(element);
        var settings = element.getChild("finch");
        if (settings == null) return;
        try {
            command = new FinchCommand(
                    FinchCommand.Operation.valueOf(settings.getAttributeValue("command", "RUN")),
                    settings.getAttributeValue("manifest", "finch.toml"),
                    settings.getAttributeValue("package", ""),
                    settings.getAttributeValue("binary", ""),
                    settings.getAttributeValue("arguments", ""),
                    Boolean.parseBoolean(settings.getAttributeValue("workspace")),
                    Boolean.parseBoolean(settings.getAttributeValue("release")),
                    Boolean.parseBoolean(settings.getAttributeValue("terminal")));
        } catch (IllegalArgumentException invalid) {
            throw new InvalidDataException("Unsupported Finch command", invalid);
        }
    }
}
