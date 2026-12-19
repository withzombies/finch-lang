package org.finchlang.jetbrains;

import com.intellij.openapi.actionSystem.ActionUpdateThread;
import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.project.DumbAwareAction;
import com.intellij.openapi.vfs.LocalFileSystem;

/** Build all Finch packages from the Build menu, including a standalone package. */
public final class FinchBuildAction extends DumbAwareAction {
    @Override public ActionUpdateThread getActionUpdateThread() { return ActionUpdateThread.BGT; }

    @Override
    public void update(AnActionEvent event) {
        var project = event.getProject();
        String base = project == null ? null : project.getBasePath();
        var file = base == null ? null : LocalFileSystem.getInstance().findFileByPath(base + "/finch.toml");
        event.getPresentation().setEnabledAndVisible(file != null && !file.isDirectory());
    }

    @Override
    public void actionPerformed(AnActionEvent event) {
        var project = event.getProject();
        if (project == null) return;
        FinchLauncher.launch(project, new FinchCommand(FinchCommand.Operation.BUILD,
                "finch.toml", "", "", "", true, false, false), false);
    }
}
