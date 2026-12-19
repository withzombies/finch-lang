package org.finchlang.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.util.EnvironmentUtil;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.regex.Pattern;

/** Only launch named tools from the user's environment, never the project directory. */
final class FinchTools {
    private FinchTools() {}

    enum Tool {
        FINCH("finch", "FINCH_BIN"),
        LSP("finch-lsp", "FINCH_LSP_BIN"),
        LLDB("lldb-dap", "FINCH_LLDB_DAP_BIN");

        final String executable;
        final String override;

        Tool(String executable, String override) {
            this.executable = executable;
            this.override = override;
        }
    }

    static Path locate(Tool tool, Map<String, String> environment, String home) {
        String override = environment.get(tool.override);
        if (override != null && !override.isBlank()) return executable(override, "");
        var directories = new ArrayList<String>();
        if (tool == Tool.LSP && environment.containsKey(Tool.FINCH.override)) {
            Path finch = executable(environment.get(Tool.FINCH.override), "");
            if (finch != null) directories.add(finch.getParent().toString());
        }
        if (home != null && !home.isBlank()) {
            directories.add(home + "/.cargo/bin");
            directories.add(home + "/.local/bin");
        }
        String path = environment.getOrDefault("PATH", "");
        directories.addAll(List.of(path.split(Pattern.quote(File.pathSeparator))));
        for (String directory : directories) {
            Path binary = executable(directory, tool.executable);
            if (binary != null) return binary;
        }
        return null;
    }

    private static Path executable(String directory, String name) {
        try {
            Path path = Path.of(directory).resolve(name);
            if (path.isAbsolute() && Files.isRegularFile(path) && Files.isExecutable(path)) {
                return path.normalize();
            }
        } catch (InvalidPathException ignored) {
            // Ignore malformed search directories and report an invalid explicit override.
        }
        return null;
    }

    static Path find(Tool tool) {
        return locate(tool, EnvironmentUtil.getEnvironmentMap(), System.getProperty("user.home"));
    }

    static GeneralCommandLine command(Path executable, Path directory) {
        return new GeneralCommandLine(executable.toString())
                .withWorkDirectory(directory.toFile())
                .withCharset(StandardCharsets.UTF_8)
                .withParentEnvironmentType(GeneralCommandLine.ParentEnvironmentType.CONSOLE);
    }

    static Path require(Tool tool) throws ExecutionException {
        Path path = find(tool);
        if (path == null) {
            throw new ExecutionException("Cannot find " + tool.executable + ". Set " + tool.override
                    + " to the absolute executable path and restart the IDE.");
        }
        return path;
    }
}
