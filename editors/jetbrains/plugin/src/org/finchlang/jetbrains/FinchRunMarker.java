package org.finchlang.jetbrains;

import com.intellij.execution.lineMarker.ExecutorAction;
import com.intellij.execution.lineMarker.RunLineMarkerContributor;
import com.intellij.icons.AllIcons;
import com.intellij.openapi.project.DumbAware;
import com.intellij.psi.PsiElement;

public final class FinchRunMarker extends RunLineMarkerContributor implements DumbAware {
    @Override
    public Info getInfo(PsiElement element) {
        if (element.getParent() instanceof FinchParserDefinition.Declaration d && d.isMain(element)
                && FinchRunProducer.commandFor(element) != null) {
            return new Info(AllIcons.RunConfigurations.TestState.Run, ExecutorAction.getActions(0),
                    e -> "Run or debug Finch");
        }
        return null;
    }
}
