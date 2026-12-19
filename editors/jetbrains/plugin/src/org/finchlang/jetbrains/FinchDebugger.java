package org.finchlang.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.ExecutionResult;
import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.execution.runners.ExecutionEnvironment;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.util.SystemInfo;
import com.intellij.platform.dap.DapBreakpointsDescription;
import com.intellij.platform.dap.DebugAdapterDescriptor;
import com.intellij.platform.dap.DebugAdapterId;
import com.intellij.platform.dap.DebugAdapterSupportProvider;
import com.intellij.platform.dap.connection.CommandLineDebugAdapterHandle;
import com.intellij.platform.dap.connection.DebugAdapterHandle;
import com.intellij.util.EnvironmentUtil;
import com.intellij.xdebugger.breakpoints.XBreakpoint;
import com.intellij.xdebugger.breakpoints.XBreakpointProperties;
import com.intellij.xdebugger.breakpoints.XBreakpointType;
import java.nio.file.Files;
import java.nio.file.Path;
import kotlin.coroutines.Continuation;

/** Use the platform DAP client for breakpoints, threads, frames and variables. */
public final class FinchDebugger implements DebugAdapterSupportProvider<FinchDebugger.Id> {
    static final Id ID = new Id();

    public static final class Id extends DebugAdapterId {
        private Id() { super("finch-lldb", "Finch LLDB"); }
    }

    // The platform requires a distinct exception type. Finch has no exceptions,
    // so this marker is deliberately never registered as a breakpoint.
    private abstract static class NoExceptions
            extends XBreakpointType<XBreakpoint<XBreakpointProperties<?>>, XBreakpointProperties<?>> {
        NoExceptions() { super("finch-no-exceptions", "Finch"); }
    }

    @Override public Id getAdapterId() { return ID; }

    @Override public DebugAdapterDescriptor<Id> createDebugAdapterDescriptor(Project project) {
        return new DebugAdapterDescriptor<>() {
            @Override public Id getId() { return ID; }

            @Override
            public DapBreakpointsDescription getBreakpointsDescription() {
                return new DapBreakpointsDescription(FinchLineBreakpoint.class, NoExceptions.class, null);
            }

            @Override
            public Object launchDebugAdapter(ExecutionEnvironment env, ExecutionResult result, String session,
                    Continuation<? super DebugAdapterHandle> continuation) throws ExecutionException {
                return new CommandLineDebugAdapterHandle(adapterCommand(Path.of(project.getBasePath())));
            }
        };
    }

    static GeneralCommandLine adapterCommand(Path directory) throws ExecutionException {
        var tool = FinchTools.Tool.LLDB;
        Path adapter = FinchTools.find(tool);
        if (adapter != null) return FinchTools.command(adapter, directory);
        Path xcrun = Path.of("/usr/bin/xcrun");
        String override = EnvironmentUtil.getValue(tool.override);
        if ((override == null || override.isBlank()) && SystemInfo.isMac && Files.isExecutable(xcrun)) {
            return FinchTools.command(xcrun, directory).withParameters("lldb-dap");
        }
        throw new ExecutionException("Install lldb-dap or set FINCH_LLDB_DAP_BIN to its absolute path.");
    }
}
