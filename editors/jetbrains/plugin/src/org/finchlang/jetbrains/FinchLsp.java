package org.finchlang.jetbrains;

import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.ide.trustedProjects.TrustedProjects;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.lsp.api.LspClient;
import com.intellij.platform.lsp.api.LspIntegrationProvider;
import com.intellij.platform.lsp.api.ProjectWideLspClientDescriptor;
import com.intellij.platform.lsp.api.lsWidget.LspClientWidgetItem;
import java.nio.file.Path;

/** Project-wide stdio connection for compiler diagnostics and cross-references. */
public final class FinchLsp implements LspIntegrationProvider {
    @Override
    public void fileOpened(Project project, VirtualFile file, LspClientStarter starter) {
        if (!isSource(file) || !TrustedProjects.isProjectTrusted(project)) return;
        Path binary = FinchTools.find(FinchTools.Tool.LSP);
        if (binary != null) starter.ensureClientStarted(new Descriptor(project, binary));
    }

    @Override
    public LspClientWidgetItem createWidgetItem(LspClient client, VirtualFile currentFile) {
        return new LspClientWidgetItem(client, currentFile, FinchIcons.FINCH, null);
    }

    private static boolean isSource(VirtualFile file) {
        return !file.isDirectory() && file.getFileType() == FinchFileType.INSTANCE;
    }

    static final class Descriptor extends ProjectWideLspClientDescriptor {
        private final Path binary;

        Descriptor(Project project, Path binary) {
            super(project, "Finch");
            this.binary = binary;
        }

        @Override public boolean isSupportedFile(VirtualFile file) { return isSource(file); }
        @Override public String getLanguageId(VirtualFile file) { return "finch"; }

        @Override
        public GeneralCommandLine createCommandLine() {
            String base = getProject().getBasePath();
            Path cwd = base != null ? Path.of(base) : binary.getParent();
            return FinchTools.command(binary, cwd).withParameters("--stdio");
        }

        @Override
        public boolean equals(Object other) {
            return other instanceof Descriptor descriptor && getProject() == descriptor.getProject()
                    && binary.equals(descriptor.binary);
        }

        @Override public int hashCode() { return 31 * getProject().hashCode() + binary.hashCode(); }
    }
}
