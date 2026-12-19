package org.finchlang.jetbrains;

import com.intellij.execution.actions.ConfigurationContext;
import com.intellij.execution.actions.LazyRunConfigurationProducer;
import com.intellij.execution.configurations.ConfigurationFactory;
import com.intellij.openapi.project.DumbAware;
import com.intellij.openapi.util.Ref;
import com.intellij.psi.PsiElement;
import java.nio.file.Path;

/** Match only Finch entry points. No process or TOML parsing in a read action. */
public final class FinchRunProducer extends LazyRunConfigurationProducer<FinchRunConfiguration>
        implements DumbAware {
    @Override public ConfigurationFactory getConfigurationFactory() { return FinchConfigurationType.factory(); }

    static FinchCommand commandFor(PsiElement element) {
        if (element == null || !(element.getContainingFile() instanceof FinchParserDefinition.SourceFile source)) {
            return null;
        }
        var file = source.getVirtualFile();
        if (file == null) return null;
        var project = source.getProject();
        var manifest = FinchCommand.nearestManifest(file, project.getBasePath());
        if (manifest == null) return null;
        Path relative = manifest.toNioPath().getParent().relativize(file.toNioPath());
        String binary;
        if (relative.equals(Path.of("src", "main.finch"))) binary = "";
        else if (Path.of("src", "bin").equals(relative.getParent())) binary = file.getNameWithoutExtension();
        else return null;
        return FinchCommand.run(FinchCommand.relative(project, manifest), binary);
    }

    @Override
    protected boolean setupConfigurationFromContext(FinchRunConfiguration config, ConfigurationContext context,
                                                    Ref<PsiElement> source) {
        FinchCommand command = commandFor(context.getPsiLocation());
        if (command == null) return false;
        config.configure(command);
        String label = command.binary().isBlank() ? context.getProject().getName() : command.binary();
        if (!"finch.toml".equals(command.manifest())) {
            label = Path.of(command.manifest()).getParent() + (command.binary().isBlank() ? "" : " / " + label);
        }
        config.setName("Finch • " + label);
        return true;
    }

    @Override
    public boolean isConfigurationFromContext(FinchRunConfiguration config, ConfigurationContext context) {
        FinchCommand entry = commandFor(context.getPsiLocation());
        FinchCommand saved = config.command();
        return entry != null && saved.operation() == FinchCommand.Operation.RUN
                && saved.packageName().isEmpty() && saved.manifest().equals(entry.manifest())
                && saved.binary().equals(entry.binary());
    }
}
