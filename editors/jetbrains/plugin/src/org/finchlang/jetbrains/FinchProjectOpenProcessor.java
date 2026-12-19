package org.finchlang.jetbrains;

import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.PlatformProjectOpenProcessor;
import com.intellij.projectImport.ProjectOpenProcessor;
import javax.swing.Icon;
import kotlin.coroutines.Continuation;

/** File | Open accepts either the manifest itself or its containing directory. */
public final class FinchProjectOpenProcessor extends ProjectOpenProcessor {
    @Override public String getName() { return "Finch"; }
    @Override public Icon getIcon(VirtualFile file) { return FinchIcons.FINCH; }

    @Override
    public boolean canOpenProject(VirtualFile file) {
        VirtualFile manifest = file.isDirectory() ? file.findChild("finch.toml") : file;
        return manifest != null && !manifest.isDirectory() && manifest.isInLocalFileSystem()
                && "finch.toml".equals(manifest.getName());
    }

    @Override public boolean isProjectFile(VirtualFile file) { return !file.isDirectory() && canOpenProject(file); }

    @Override
    public Object openProjectAsync(VirtualFile file, ProjectOpenOptions options,
                                   Continuation<? super Project> continuation) {
        VirtualFile root = file.isDirectory() ? file : file.getParent();
        // Delegate .idea creation, frame reuse and the trust prompt to the IDE.
        return PlatformProjectOpenProcessor.getInstance().openProjectAsync(root, options, continuation);
    }
}
