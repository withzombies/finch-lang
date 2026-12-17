package org.finchlang.jetbrains;

import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.lsp.api.LspServer;
import com.intellij.platform.lsp.api.LspServerSupportProvider;
import com.intellij.platform.lsp.api.ProjectWideLspServerDescriptor;
import com.intellij.platform.lsp.api.lsWidget.LspServerWidgetItem;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Objects;

/**
 * Connects JetBrains' built-in Platform LSP client ({@code com.intellij.modules.lsp})
 * to {@code finch-lsp} for {@code .finch} source files.
 *
 * <p>If {@code finch-lsp} is not installed yet, {@link #fileOpened} silently returns
 * without starting a server so the IDE never displays noisy startup error popups.
 * <p>Targets {@link LspServerSupportProvider} / {@link ProjectWideLspServerDescriptor}
 * (soft-deprecated in 2026.3 in favor of {@code LspIntegrationProvider}) so a single
 * compiled JAR works cleanly across JetBrains 2023.2–2026.3+ profiles.
 */
@SuppressWarnings("deprecation")
public final class FinchLspServerSupportProvider implements LspServerSupportProvider {
    private static final String ENV_LSP_BIN = "FINCH_LSP_BIN";
    private static final String BINARY_NAME = "finch-lsp";

    @Override
    public void fileOpened(Project project, VirtualFile file, LspServerStarter serverStarter) {
        if (project == null || file == null || serverStarter == null || file.isDirectory()) {
            return;
        }
        if (!isFinchFile(file)) {
            return;
        }
        Path executable = resolveFinchLspExecutable();
        if (executable == null) {
            return;
        }
        serverStarter.ensureServerStarted(new FinchLspServerDescriptor(project, executable.toString()));
    }

    @Override
    public LspServerWidgetItem createLspServerWidgetItem(LspServer lspServer, VirtualFile currentFile) {
        return new LspServerWidgetItem(lspServer, currentFile, FinchIcons.FINCH, null);
    }

    static boolean isFinchFile(VirtualFile file) {
        if (file == null || file.isDirectory()) {
            return false;
        }
        String ext = file.getExtension();
        return ext != null && ext.equalsIgnoreCase("finch");
    }

    static Path resolveFinchLspExecutable() {
        // 1. Explicit override via FINCH_LSP_BIN
        String envBin = System.getenv(ENV_LSP_BIN);
        if (envBin != null && !envBin.isBlank()) {
            Path candidate = toExecutablePath(envBin.trim());
            if (candidate != null) {
                return candidate;
            }
        }

        // 2. ~/.cargo/bin/finch-lsp and ~/.local/bin/finch-lsp
        String userHome = System.getProperty("user.home");
        if (userHome != null && !userHome.isBlank()) {
            Path cargoBin = toExecutablePath(Paths.get(userHome, ".cargo", "bin", BINARY_NAME));
            if (cargoBin != null) {
                return cargoBin;
            }
            Path localBin = toExecutablePath(Paths.get(userHome, ".local", "bin", BINARY_NAME));
            if (localBin != null) {
                return localBin;
            }
        }

        // 3. PATH lookup
        String pathEnv = System.getenv("PATH");
        if (pathEnv != null && !pathEnv.isBlank()) {
            for (String dir : pathEnv.split(java.util.regex.Pattern.quote(File.pathSeparator))) {
                if (dir.isBlank()) {
                    continue;
                }
                Path candidate = toExecutablePath(dir, BINARY_NAME);
                if (candidate != null) {
                    return candidate;
                }
            }
        }

        return null;
    }

    private static Path toExecutablePath(String first, String... more) {
        try {
            return toExecutablePath(Paths.get(first, more));
        } catch (InvalidPathException ignored) {
            return null;
        }
    }

    private static Path toExecutablePath(Path path) {
        if (path != null && Files.isRegularFile(path) && Files.isExecutable(path)) {
            return path.toAbsolutePath().normalize();
        }
        return null;
    }

    static final class FinchLspServerDescriptor extends ProjectWideLspServerDescriptor {
        private final String executablePath;

        FinchLspServerDescriptor(Project project, String executablePath) {
            super(project, "Finch");
            this.executablePath = executablePath;
        }

        @Override
        public boolean isSupportedFile(VirtualFile file) {
            return isFinchFile(file);
        }

        @Override
        public String getLanguageId(VirtualFile file) {
            return "finch";
        }

        @Override
        public GeneralCommandLine createCommandLine() {
            GeneralCommandLine cmd = new GeneralCommandLine(executablePath)
                    .withCharset(StandardCharsets.UTF_8);
            String basePath = getProject().getBasePath();
            if (basePath != null && !basePath.isEmpty()) {
                cmd.withWorkDirectory(basePath);
            }
            return cmd;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof FinchLspServerDescriptor other)) {
                return false;
            }
            return Objects.equals(getProject(), other.getProject())
                    && Objects.equals(executablePath, other.executablePath);
        }

        @Override
        public int hashCode() {
            return Objects.hash(getProject(), executablePath);
        }
    }
}
