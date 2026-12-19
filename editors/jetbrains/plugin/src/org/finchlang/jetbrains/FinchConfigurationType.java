package org.finchlang.jetbrains;

import com.intellij.execution.configurations.ConfigurationFactory;
import com.intellij.execution.configurations.ConfigurationTypeBase;
import com.intellij.execution.configurations.ConfigurationTypeUtil;
import com.intellij.openapi.project.Project;

public final class FinchConfigurationType extends ConfigurationTypeBase {
    public FinchConfigurationType() {
        super("Finch", "Finch", "Build, run, debug or test a Finch project", FinchIcons.FINCH);
        addFactory(new ConfigurationFactory(this) {
            @Override public String getId() { return "Finch"; }

            @Override
            public FinchRunConfiguration createTemplateConfiguration(Project project) {
                return new FinchRunConfiguration(project, this);
            }
        });
    }

    static ConfigurationFactory factory() {
        return ConfigurationTypeUtil.findConfigurationType(FinchConfigurationType.class)
                .getConfigurationFactories()[0];
    }
}
