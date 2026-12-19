package org.finchlang.jetbrains;

import com.intellij.execution.ProgramRunnerUtil;
import com.intellij.execution.RunManager;
import com.intellij.execution.RunnerAndConfigurationSettings;
import com.intellij.execution.executors.DefaultDebugExecutor;
import com.intellij.execution.executors.DefaultRunExecutor;
import com.intellij.openapi.project.Project;

/** Give the toolbar and Run | Edit Configurations the same command as the project window. */
final class FinchLauncher {
    private FinchLauncher() {}

    static void launch(Project project, FinchCommand command, boolean debug) {
        var manager = RunManager.getInstance(project);
        var settings = findOrCreate(manager, command);
        manager.setSelectedConfiguration(settings);
        ProgramRunnerUtil.executeConfiguration(settings, debug
                ? DefaultDebugExecutor.getDebugExecutorInstance()
                : DefaultRunExecutor.getRunExecutorInstance());
    }

    private static RunnerAndConfigurationSettings findOrCreate(RunManager manager, FinchCommand command) {
        for (var candidate : manager.getConfigurationSettingsList(FinchConfigurationType.class)) {
            if (candidate.getConfiguration() instanceof FinchRunConfiguration config
                    && command.equals(config.command())) return candidate;
        }
        String label = command.workspace() ? "workspace" : command.packageName();
        if (!command.binary().isBlank() && !command.binary().equals(label)) label += " / " + command.binary();
        String name = command.operation() + (label.isEmpty() ? "" : " • " + label);
        var settings = manager.createConfiguration(name, FinchConfigurationType.factory());
        ((FinchRunConfiguration) settings.getConfiguration()).configure(command);
        manager.setUniqueNameIfNeeded(settings);
        manager.setTemporaryConfiguration(settings);
        return settings;
    }
}
