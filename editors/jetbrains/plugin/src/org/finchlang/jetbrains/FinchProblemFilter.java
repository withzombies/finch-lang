package org.finchlang.jetbrains;

import com.intellij.execution.filters.Filter;
import com.intellij.execution.filters.OpenFileHyperlinkInfo;
import com.intellij.openapi.project.DumbAware;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.LocalFileSystem;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.util.regex.Pattern;

/** Link both primary and secondary spans, including source paths with spaces. */
final class FinchProblemFilter implements Filter, DumbAware {
    private static final Pattern SPAN = Pattern.compile("^\\s*(?:-->|:::)\\s+(.+\\.finch):(\\d+):(\\d+)\\s*$");
    private final Project project;
    private final Path directory;

    FinchProblemFilter(Project project, Path directory) {
        this.project = project;
        this.directory = directory;
    }

    record Location(Path file, int line, int column, int start, int end) {}

    static Location parse(Path directory, String line) {
        var match = SPAN.matcher(line);
        if (!match.matches()) return null;
        try {
            int row = Integer.parseInt(match.group(2));
            int col = Integer.parseInt(match.group(3));
            if (row < 1 || col < 1) return null;
            return new Location(directory.resolve(match.group(1)).normalize(),
                    row - 1, col - 1, match.start(1), match.end(3));
        } catch (InvalidPathException | NumberFormatException ignored) {
            return null;
        }
    }

    @Override
    public Result applyFilter(String line, int entireLength) {
        var location = parse(directory, line);
        if (location == null) return null;
        var file = LocalFileSystem.getInstance().findFileByNioFile(location.file);
        if (file == null) return null;
        int offset = entireLength - line.length();
        return new Result(offset + location.start, offset + location.end,
                new OpenFileHyperlinkInfo(project, file, location.line, location.column));
    }
}
