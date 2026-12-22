# Command-Line Parsing (`cli`)

[API reference](../api/index.md) · [`cli`](../api/cli.md)

Test a flag by passing arguments directly to `parseArgs`. The command name
stays out of the argument list.

```finch
import cli

func main() -> Result<Void, cli.CliError> {
    let command = cli.Command.new("scan").flag(cli.Flag.bool("verbose", short: "v"))
    let quiet = command.parseArgs([])?
    let verbose = command.parseArgs(["-v"])?
    precondition(!quiet.bool("verbose"))
    precondition(verbose.bool("verbose"))
    return .ok(())
}
```

The `cli` module provides a declarative, `clap`-style command-line parser with zero manual index loops. It supports boolean flags (`--verbose`, `-v`), string and integer options (`--out FILE`, `--out=FILE`, `-o FILE`), optional non-negative integer validation, required and optional positional arguments, `--` end-of-options handling, trailing `rest` arguments, built-in `-h`/`--help` handling, and aligned help text generation.

- **`Send`**: `Command`, `FlagSpec`, `OptSpec`, `ArgSpec`, `Matches`, and `CliError` are all immutable value types and automatically `Send`.
- **`onExit` safety**: Building `Command` specs, calling `parseArgs(_:)`, and rendering `helpText()` are pure value operations. `parseProcess()` reads `process.args()`.

---

## Defining Specs: `Flag`, `Opt`, and `Arg`

All three factory namespaces return immutable spec structs (`FlagSpec`, `OptSpec`, `ArgSpec`) that derive `Equatable` and `Debug`:

| Factory | Signature | Description |
| :--- | :--- | :--- |
| `Flag.bool` | `pub static func bool(_ long: String, short: String = "", help: String = "") -> FlagSpec` | Boolean flag (`--long`, optional `-short`). |
| `Opt.string` | `pub static func string(_ long: String, short: String = "", default defaultValue: String = "", valueName: String = "VALUE", help: String = "") -> OptSpec` | String-valued option. |
| `Opt.int` | `pub static func int(_ long: String, short: String = "", default defaultValue: Int = 0, nonNegative: Bool = false, valueName: String = "N", help: String = "") -> OptSpec` | Integer-valued option; when `nonNegative: true`, negative integers return `.err(.invalidInt(...))`. |
| `Arg.required` | `pub static func required(_ name: String, help: String = "") -> ArgSpec` | Required positional argument (skipped when `-h`/`--help` is passed). |
| `Arg.optional` | `pub static func optional(_ name: String, default defaultValue: String = "", help: String = "") -> ArgSpec` | Optional positional argument with fallback `default:`. |

---

## Building & Parsing with `Command`

`Command` is immutable; each builder method returns an updated copy.

| Method | Signature | Description |
| :--- | :--- | :--- |
| `Command.new` | `pub static func new(_ name: String) -> Command` | Creates an empty command named `name`. |
| `version` | `pub func version(_ text: String) -> Command` | Sets the version header shown in `helpText()`. |
| `about` | `pub func about(_ text: String) -> Command` | Sets the short description shown in `helpText()`. |
| `flag` | `pub func flag(_ spec: FlagSpec) -> Command` | Registers a boolean flag. |
| `option` | `pub func option(_ spec: OptSpec) -> Command` | Registers a valued option. |
| `arg` | `pub func arg(_ spec: ArgSpec) -> Command` | Registers a positional argument (in declaration order). |
| `allowRest` | `pub func allowRest() -> Command` | Accepts extra positional arguments into `matches.rest` instead of failing with `.unexpectedPositional`. |
| `parseArgs` | `pub func parseArgs(_ args: [String]) -> Result<Matches, CliError>` | Parses an explicit argument array (excluding `argv[0]`) — ideal for unit tests. |
| `parseProcess` | `pub func parseProcess() -> Result<Matches, CliError>` | Parses `process.args()` with `argv[0]` automatically stripped. |
| `helpText` | `pub func helpText() -> String` | Renders aligned `USAGE:`, `ARGS:`, and `OPTIONS:` sections (always including `-h, --help`). |

### Optional arguments before required ones

The parser reserves one value for each required argument. It assigns
extra values to optional arguments from left to right. This lets a
command advertise `relocate [source] <destination>` and accept both
forms shown in its help.

```finch
import cli

func main() -> Result<Void, cli.CliError> {
    let moveFiles = cli.Command.new("relocate")
        .arg(cli.Arg.optional("source", default: "."))
        .arg(cli.Arg.required("destination"))
    let one = moveFiles.parseArgs(["archive"])?
    precondition(one.arg("source") == "." && one.arg("destination") == "archive")
    let two = moveFiles.parseArgs(["notes", "archive"])?
    precondition(two.arg("source") == "notes" && two.arg("destination") == "archive")
    return .ok(())
}
```

### Choosing option names

Declare the names without their command-line dashes. For example,
`cli.Opt.string("output", short: "o")` accepts both `--output` and `-o`.
Omit `short:` to offer only the long form.

Both parse methods check the command before consuming arguments. They
return `.err(.validation(message))` if the command breaks any of these rules.

- Give each flag and option a nonempty long name without `=`. A bare `--`
  ends option parsing, and the first `=` starts the value.
- A short name is one grapheme cluster and cannot start with `-`.
- Keep spellings unique across flags and options. The built-in `-h` and
  `--help` are reserved. Positional names must be unique among positionals.
- Use a non-negative default when `nonNegative: true`.

**Reject** a name like `"output=file"`. Put the value in the argument list
or supply it as the option's default.

```finch
import cli

func main() -> Result<Void, cli.CliError> {
    let export = cli.Command.new("export")
    let invalid = export.option(cli.Opt.string("output=file"))
    precondition(invalid.parseArgs([]).isErr)

    let command = export.option(cli.Opt.string("output", short: "o"))
    let args = command.parseArgs(["--output=report=1.txt"])?
    precondition(args.string("output") == "report=1.txt")
    return .ok(())
}
```

---

## Reading Results with `Matches`

| Member | Type / Signature | Description |
| :--- | :--- | :--- |
| `helpRequested` | `pub let helpRequested: Bool` | `true` when `-h` or `--help` was present. |
| `rest` | `pub let rest: [String]` | Trailing positional arguments (requires `.allowRest()`). |
| `bool` | `pub func bool(_ name: String) -> Bool` | `true` if flag `name` was supplied (`false` otherwise). |
| `string` | `pub func string(_ name: String) -> String` | Supplied string value, or its declared `default:`. |
| `optString` | `pub func optString(_ name: String) -> String?` | The last supplied value, or `nil`. |
| `strings` | `pub func strings(_ name: String) -> [String]` | Every supplied value in order, as in `--peer a --peer b`. |
| `int` | `pub func int(_ name: String) -> Int` | Supplied integer value, or its declared `default:`. |
| `optInt` | `pub func optInt(_ name: String) -> Int?` | The last supplied value, or `nil`. |
| `ints` | `pub func ints(_ name: String) -> [Int]` | Every supplied value in order. |
| `arg` | `pub func arg(_ name: String) -> String` | Supplied positional argument value, or its declared `default:`. |

---

## Errors (`CliError`)

`CliError` derives `Equatable` and `Debug` and implements `Display` via `message()`:

| Case | Meaning |
| :--- | :--- |
| `.unknownOption(String)` | Unrecognized `--flag`, `--option`, or `-s`. |
| `.missingValue(String)` | Valued option reached end of arguments without a value. |
| `.invalidInt(String, String)` | Integer option failed parsing or violated `nonNegative: true`. |
| `.missingPositional(String)` | Required positional argument was omitted (and `--help` was not requested). |
| `.unexpectedPositional(String)` | Extra positional argument passed without `.allowRest()`. |
| `.validation(String)` | Invalid command specification or a custom command-level validation error. |

---

## Example

```finch
import cli

func buildCommand() -> cli.Command {
    cli.Command.new("fetch")
        .version("0.2.0")
        .about("Download resources")
        .flag(cli.Flag.bool("verbose", short: "v", help: "Verbose logging"))
        .option(cli.Opt.string("output", short: "o", default: "out.bin", valueName: "FILE", help: "Output file"))
        .option(cli.Opt.int("retries", short: "r", default: 3, nonNegative: true, help: "Retry count"))
        .arg(cli.Arg.required("url", help: "Target URL"))
        .arg(cli.Arg.optional("mode", default: "fast", help: "Fetch mode"))
        .allowRest()
}

func main() {
    let cmd = buildCommand()

    let argv = ["-v", "--output=data.json", "--retries", "5", "https://example.com", "safe", "extra", "--", "-literal"]
    match cmd.parseArgs(argv) {
        case let .ok(m) => {
            assert(!m.helpRequested)
            assert(m.bool("verbose"))
            assert(m.string("output") == "data.json")
            assert(m.optString("output") == .some("data.json"))
            assert(m.int("retries") == 5)
            assert(m.arg("url") == "https://example.com")
            assert(m.arg("mode") == "safe")
            assert(m.rest == ["extra", "-literal"])
        }
        case .err(_) => assert(false)
    }

    // Defaults and --help handling
    match cmd.parseArgs(["--help"]) {
        case let .ok(m) => assert(m.helpRequested)
        case .err(_) => assert(false)
    }
    assert(cmd.parseArgs([]) == .err(.missingPositional("url")))
    assert(cmd.parseArgs(["-r", "-1", "https://example.com"]) == .err(.invalidInt("-r", "-1")))
    assert(cmd.helpText().contains("USAGE:"))
}
```
