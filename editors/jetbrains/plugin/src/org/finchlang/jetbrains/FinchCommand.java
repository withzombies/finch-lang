package org.finchlang.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.ide.trustedProjects.TrustedProjects;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.util.execution.ParametersListUtil;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/** Immutable snapshot shared by the settings editor, gutter and project tool window. */
record FinchCommand(Operation operation, String manifest, String packageName, String binary,
                    String arguments, boolean workspace, boolean release, boolean terminal) {
    enum Operation {
        RUN, BUILD, CHECK, TEST, LINT;
        String verb() { return name().toLowerCase(Locale.ROOT); }
        @Override public String toString() { return "finch " + verb(); }
        boolean supportsBinary() { return this == RUN || this == BUILD; }
    }

    static FinchCommand run(String manifest, String target) {
        return new FinchCommand(Operation.RUN, manifest, "", target, "", false, false, false);
    }

    static VirtualFile nearestManifest(VirtualFile file, String basePath) {
        if (basePath == null || !file.isInLocalFileSystem()
                || !file.toNioPath().startsWith(Path.of(basePath))) return null;
        for (VirtualFile dir = file; dir != null; dir = dir.getParent()) {
            if (dir.isDirectory()) {
                VirtualFile manifest = dir.findChild("finch.toml");
                if (manifest != null && !manifest.isDirectory()) return manifest;
            }
            if (basePath.equals(dir.getPath())) break;
        }
        return null;
    }

    static String relative(Project project, VirtualFile file) {
        return Path.of(project.getBasePath()).relativize(file.toNioPath()).toString();
    }

    String validate() {
        if (manifest.isBlank()) return "Choose the project's finch.toml";
        try {
            if (!Path.of("finch.toml").equals(Path.of(manifest).getFileName())) {
                return "Manifest must be a finch.toml file";
            }
        } catch (InvalidPathException error) {
            return "Invalid path to finch.toml";
        }
        if (packageName.startsWith("-") || binary.startsWith("-")) return "Invalid package or binary name";
        if (workspace && (!packageName.isEmpty() || operation == Operation.RUN || !binary.isEmpty())) {
            return "Choose either the whole workspace or one package or binary";
        }
        if (!operation.supportsBinary() && !binary.isEmpty()) return "Only build and run select a binary";
        if ((!arguments.isEmpty() || terminal) && operation != Operation.RUN) return "Only run takes program arguments or a terminal";
        if (release && operation == Operation.LINT) return "Lint has no release profile";
        return null;
    }

    Path resolveManifest(Project project) throws ExecutionException {
        String problem = validate();
        if (problem != null) throw new ExecutionException(problem);
        if (!TrustedProjects.isProjectTrusted(project)) {
            throw new ExecutionException("Trust this project before running Finch commands");
        }
        if (project.getBasePath() == null) throw new ExecutionException("Open a Finch project first");
        return Path.of(project.getBasePath()).resolve(manifest).normalize();
    }

    List<String> programArguments() {
        // Use the IDE's quoting convention. No shell ever sees these strings.
        return ParametersListUtil.parse(arguments, false, true);
    }

    List<String> parameters(Path resolvedManifest) {
        List<String> parameters = new ArrayList<>(List.of(
                operation.verb(), "--manifest-path", resolvedManifest.toString()));
        if (workspace) parameters.add("--workspace");
        if (!packageName.isBlank()) parameters.addAll(List.of("-p", packageName));
        if (!binary.isBlank()) parameters.addAll(List.of("--bin", binary));
        if (release) parameters.add("--release");
        if (!arguments.isBlank()) {
            parameters.add("--");
            parameters.addAll(programArguments());
        }
        return List.copyOf(parameters);
    }

    FinchCommand buildForDebug(FinchWorkspace.Binary target) {
        return new FinchCommand(Operation.BUILD, manifest, target.packageName(), target.name(), "",
                false, false, false);
    }
}
