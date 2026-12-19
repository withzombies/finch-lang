package org.finchlang.jetbrains;

import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.intellij.execution.ExecutionException;
import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.execution.process.CapturingProcessHandler;
import com.intellij.openapi.progress.ProgressIndicator;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;

/** The package manager resolves workspace membership and native output paths. */
record FinchWorkspace(Path root, List<Member> members, String currentPackage) {
    record Member(String name, Path manifest, List<Binary> binaries) {
        @Override public String toString() { return name; }
    }

    record Binary(String packageName, String name, Path source, Path executable, boolean main) {
        @Override public String toString() { return name; }
    }

    static FinchWorkspace load(Path finch, Path manifest, ProgressIndicator indicator) throws ExecutionException {
        var command = FinchTools.command(finch, manifest.getParent()).withParameters(
                "metadata", "--format", "json", "--manifest-path", manifest.toString());
        return parse(capture(command, indicator, 30_000));
    }

    static String capture(GeneralCommandLine command, ProgressIndicator indicator, int timeout)
            throws ExecutionException {
        indicator.checkCanceled();
        var handler = new CapturingProcessHandler(command);
        var result = timeout == 0 ? handler.runProcessWithProgressIndicator(indicator)
                : handler.runProcessWithProgressIndicator(indicator, timeout, true);
        indicator.checkCanceled();
        if (result.isTimeout()) throw new ExecutionException("Timed out waiting for Finch metadata");
        if (result.isCancelled()) throw new ExecutionException("Finch command was cancelled");
        if (result.getExitCode() != 0) {
            String message = result.getStderr().trim();
            if (message.isBlank()) message = result.getStdout().trim();
            if (message.isBlank()) message = "Finch exited with status " + result.getExitCode();
            throw new ExecutionException(message);
        }
        return result.getStdout();
    }

    static FinchWorkspace parse(String text) throws ExecutionException {
        try {
            JsonObject metadata = JsonParser.parseString(text).getAsJsonObject();
            if (metadata.get("version").getAsInt() != 1) {
                throw new ExecutionException("Unsupported Finch metadata version. Update Finch and the plugin.");
            }
            Path root = absolute(metadata, "workspace_root");
            var names = new HashSet<String>();
            for (var item : metadata.getAsJsonArray("workspace_members")) names.add(item.getAsString());
            var members = new ArrayList<Member>();
            for (JsonElement item : metadata.getAsJsonArray("packages")) {
                var pkg = item.getAsJsonObject();
                String name = pkg.get("name").getAsString();
                if (!names.remove(name)) continue; // Exclude dependency-only packages.
                Path manifest = absolute(pkg, "manifest_path");
                Path source = absolute(pkg, "source_root");
                var binaries = new ArrayList<Binary>();
                for (JsonElement entry : pkg.getAsJsonArray("targets")) {
                    var target = entry.getAsJsonObject();
                    if (!"bin".equals(target.get("kind").getAsString())) continue;
                    Path file = absolute(target, "src_path");
                    boolean main = target.has("is_default_main")
                            ? target.get("is_default_main").getAsBoolean() : file.equals(source.resolve("main.finch"));
                    binaries.add(new Binary(name, target.get("name").getAsString(), file,
                            absolute(target, "executable"), main));
                }
                members.add(new Member(name, manifest, List.copyOf(binaries)));
            }
            if (!names.isEmpty()) throw new ExecutionException("Finch omitted workspace members " + names);
            JsonElement current = metadata.get("current_package");
            return new FinchWorkspace(root, List.copyOf(members),
                    current == null || current.isJsonNull() ? "" : current.getAsString());
        } catch (RuntimeException e) {
            throw new ExecutionException("Expected versioned JSON from finch metadata. Check FINCH_BIN.", e);
        }
    }

    private static Path absolute(JsonObject record, String key) throws ExecutionException {
        Path path = Path.of(record.get(key).getAsString());
        if (!path.isAbsolute()) throw new ExecutionException("Finch returned a relative " + key);
        return path.normalize();
    }

    /** Match the same defaults as finch run, including a virtual workspace with one main. */
    Binary select(String packageName, String binary) throws ExecutionException {
        var candidates = new ArrayList<Binary>();
        for (Member member : members) {
            if (!packageName.isBlank() && !member.name.equals(packageName)) continue;
            boolean current = packageName.isBlank() && member.name.equals(currentPackage);
            List<Binary> matches = member.binaries.stream()
                    .filter(t -> !binary.isBlank() ? t.name.equals(binary) : t.main || member.binaries.size() == 1)
                    .toList();
            if (current && (binary.isBlank() || !matches.isEmpty())) return unique(matches);
            candidates.addAll(matches);
        }
        return unique(candidates);
    }

    private static Binary unique(List<Binary> targets) throws ExecutionException {
        if (targets.isEmpty()) throw new ExecutionException("No matching executable. Choose a Finch package and binary.");
        if (targets.size() > 1) throw new ExecutionException("Several executables match. Choose a package and binary.");
        return targets.get(0);
    }
}
