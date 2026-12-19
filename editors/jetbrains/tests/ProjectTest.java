package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchCommand.Operation.*;

import com.intellij.execution.ExecutionException;
import java.nio.file.Path;
import java.util.List;

/** The launcher's package and argument choices must agree with the real finch tool. */
final class ProjectTest {
    private ProjectTest() {}

    static void run() throws Exception {
        Path path = Path.of("/my Finch app/finch.toml");
        var run = new FinchCommand(RUN, "finch.toml", "tools", "parse",
                "one   \"two words\" 'three words' \"\" --release 'x; echo y' '$(ls)'", false, true, true);
        assert run.validate() == null;
        assert run.parameters(path).equals(List.of("run", "--manifest-path", path.toString(), "-p", "tools",
                "--bin", "parse", "--release", "--", "one", "two words", "three words", "",
                "--release", "x; echo y", "$(ls)")) : run.parameters(path);
        assert new FinchCommand(CHECK, "finch.toml", "", "", "", true, false, false)
                .parameters(path).equals(List.of("check", "--manifest-path", path.toString(), "--workspace"));
        assert new FinchCommand(RUN, "finch.toml", "", "", "", true, false, false).validate() != null;
        assert new FinchCommand(BUILD, "finch.toml", "x", "", "", true, false, false).validate() != null;
        assert new FinchCommand(LINT, "finch.toml", "", "", "", false, true, false).validate() != null;
        assert new FinchCommand(TEST, "finch.toml", "", "bin", "", false, false, false).validate() != null;
        assert FinchCommand.run("wrong-file", "").validate() != null;

        var model = FinchWorkspace.parse(METADATA);
        assert model.members().size() == 2;
        assert model.select("", "").name().equals("tools");
        assert model.select("", "parse").packageName().equals("tools");
        assert model.select("client", "").name().equals("demo");
        var build = run.buildForDebug(model.select("client", ""));
        assert !build.release() && !build.terminal() && build.arguments().isEmpty();
        assert build.parameters(path).equals(List.of("build", "--manifest-path", path.toString(),
                "-p", "client", "--bin", "demo"));
        reject(() -> model.select("dep", ""));
        reject(() -> model.select("", "nonexistent"));
        reject(() -> FinchWorkspace.parse(METADATA.replace("\"tools\", \"packages\"", "null, \"packages\""))
                .select("", ""));
        reject(() -> FinchWorkspace.parse(METADATA.replace("\"version\":1", "\"version\":2")));
        reject(() -> FinchWorkspace.parse(METADATA.replace("/app/target", "./target")));
        reject(() -> FinchWorkspace.parse("not metadata"));

        String message = "  --> src/a file.finch:17:3\n";
        var location = FinchProblemFilter.parse(path.getParent(), message);
        assert location != null && location.line() == 16 && location.column() == 2;
        assert location.file().equals(Path.of("/my Finch app/src/a file.finch"));
        assert message.substring(location.start(), location.end()).equals("src/a file.finch:17:3");
        assert FinchProblemFilter.parse(path, "  ::: /full/path.finch:1:1\n").file()
                .equals(Path.of("/full/path.finch"));
        assert FinchProblemFilter.parse(path, "  --> bad.finch:0:2") == null;
        assert FinchProblemFilter.parse(path, "  --> bad.finch:9999999999999999:1") == null;
    }

    private static void reject(Request request) throws Exception {
        try {
            request.execute();
            throw new AssertionError("expected an invalid target or metadata");
        } catch (ExecutionException expected) {
            assert !expected.getMessage().isBlank();
        }
    }

    private interface Request { void execute() throws Exception; }

    private static final String METADATA = """
        {"version":1,"workspace_root":"/app","workspace_members":["tools","client"],
        "current_package":"tools", "packages":[
          {"name":"dep","manifest_path":"/dep/finch.toml","source_root":"/dep/src","targets":[]},
          {"name":"tools","manifest_path":"/app/finch.toml","source_root":"/app/src","targets":[
            {"kind":"lib","name":"tools","src_path":"/app/src/lib.finch","executable":null},
            {"kind":"bin","name":"tools","src_path":"/app/src/main.finch","executable":"/app/target/debug/tools"},
            {"kind":"bin","name":"parse","src_path":"/app/src/bin/parse.finch","executable":"/app/target/debug/parse"}
          ]},
          {"name":"client","manifest_path":"/app/client/finch.toml","source_root":"/app/client/src","targets":[
            {"kind":"bin","name":"demo","src_path":"/app/client/src/bin/demo.finch","executable":"/app/target/debug/demo"}
          ]}
        ]}
        """;
}
