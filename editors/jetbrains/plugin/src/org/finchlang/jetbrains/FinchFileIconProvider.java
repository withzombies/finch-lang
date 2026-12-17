package org.finchlang.jetbrains;

import com.intellij.ide.FileIconProvider;
import com.intellij.openapi.project.DumbAware;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import javax.swing.Icon;

/**
 * Supplies the official Finch bird icon for {@code .finch} source files
 * without replacing their TextMate {@code FileType} or syntax highlighting.
 */
public final class FinchFileIconProvider implements FileIconProvider, DumbAware {
    @Override
    public Icon getIcon(VirtualFile file, int flags, Project project) {
        if (file == null || file.isDirectory()) {
            return null;
        }
        String ext = file.getExtension();
        if (ext != null && ext.equalsIgnoreCase("finch")) {
            return FinchIcons.FINCH;
        }
        return null;
    }
}
