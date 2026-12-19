package org.finchlang.jetbrains;

import com.intellij.openapi.fileEditor.FileDocumentManager;
import com.intellij.openapi.fileTypes.FileType;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.util.TextRange;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.dap.xdebugger.DapLineBreakpointTypeBase;
import com.intellij.xdebugger.evaluation.XDebuggerEditorsProvider;

/** The adapter resolves executable source lines against Finch's DWARF line tables. */
public final class FinchLineBreakpoint extends DapLineBreakpointTypeBase {
    public FinchLineBreakpoint() {
        super("finch-line", "Finch line breakpoints", new XDebuggerEditorsProvider() {
            @Override public FileType getFileType() { return FinchFileType.INSTANCE; }
        });
    }

    @Override
    public boolean canPutAt(VirtualFile file, int line, Project project) {
        if (line < 0 || file.getFileType() != FinchFileType.INSTANCE || !file.isInLocalFileSystem()) return false;
        var doc = FileDocumentManager.getInstance().getCachedDocument(file);
        if (doc == null) return true;
        if (line >= doc.getLineCount()) return false;
        String text = doc.getText(new TextRange(doc.getLineStartOffset(line), doc.getLineEndOffset(line))).strip();
        return !text.isEmpty() && !text.startsWith("//");
    }
}
