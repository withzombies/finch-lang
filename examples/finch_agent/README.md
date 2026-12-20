# Finch Agent

Open a project in a terminal, ask a question, then review each file the
model wants to read or change. The agent can list a directory, read a file,
replace one exact excerpt, or create a file. It has no command runner.

## Try it

Use an interactive terminal with Finch and Cargo on your path. The first
build downloads the Rust crates. [Create an OpenRouter key](https://openrouter.ai/settings/keys)
and set `OPENROUTER_API_KEY` in the environment of the program. Model calls
can incur charges. You can build and run the tests without credentials.

For a first run, use a disposable directory. From the repository root in
Bash or Zsh, run

```sh
cd examples/finch_agent
finch build --release
project=$(mktemp -d)
printf 'Welcome to Finch.\n' > "$project/hello.md"
# Skip these two lines if your key is already in the environment.
printf 'OpenRouter API key (input hidden): '
read -rs OPENROUTER_API_KEY
OPENROUTER_API_KEY="$OPENROUTER_API_KEY" \
  OPENROUTER_MODEL=google/gemma-4-26b-a4b-it \
  ./target/release/finch_agent "$project"
```

Try asking *Read hello.md and change the greeting to “Hello from Finch.”*
The first review shows what would go to the model. If you approve, a later
review shows the proposed replacement. Type **y** and press **Enter** to approve an action.
**Enter** alone or **Esc** declines. A pasted answer or any other line
also declines and stays out of chat. Use **Page Up** and **Page Down** to review more
lines. After quitting, run `cat "$project/hello.md"` to inspect the result.

With `OPENROUTER_API_KEY` exported, `finch run -- /path/to/project`
builds and opens that directory. Omitting the directory opens the current
one. `OPENROUTER_MODEL` defaults to `openai/gpt-4.1-mini`. Choose a model
with [tool calling](https://openrouter.ai/docs/guides/features/tool-calling).

| Input | Effect |
| --- | --- |
| Enter | Send the current prompt, or decline an action during review |
| Esc or Ctrl+U | Clear a prompt |
| `/help` | Show local controls |
| `/clear` | Forget the transcript and file snapshots. Keep edits on disk |
| `/quit` or Ctrl+D | Close the screen |

## What leaves the machine

Finch sends your prompts, conversation history and tool descriptions to
OpenRouter. It reads candidate files locally to show a preview. Approved
listings and file contents become part of the conversation and may be
sent again on later turns. A refusal contributes a short error instead.
Use a project without secrets and review the whole preview before agreeing.

The project root rejects symlinks and paths outside the directory. The
example also excludes hidden components, `target` and `node_modules`.
It handles UTF-8 source and documentation files up to 32 KiB. A new file
requires an unused name. Edits require a prior read and one unambiguous
match. The agent checks for changes again after review and publishes the
replacement atomically. That check and the write are separate operations.
Avoid concurrent edits to the same file.

A prompt can make six requests, each with up to four tool calls. Use
`/clear` when the request reaches 192 KiB. It also clears the context
needed to edit a file, so the agent must ask to read it again.

## Follow one turn through the bridge

1. [main.finch](src/main.finch) opens a rooted filesystem and starts a
   session. [conversation.finch](src/conversation.finch) matches each tool
   result with the model's call ID before sending another request.
2. [openrouter.finch](src/openrouter.finch) uses Finch HTTP and typed JSON.
   Optional fields with `= nil` accept omitted values. The response decoder
   tolerates extra metadata. [tools.finch](src/tools.finch) decodes tool
   arguments strictly using the shapes in [definitions.finch](src/definitions.finch).
3. [console/finch.toml](console/finch.toml) selects one function directly
   from the public [Crossterm crate](https://docs.rs/crossterm/0.29.0/crossterm/style/fn.available_color_count.html).
   Bindgen turns `style::available_color_count` into `availableColorCount()`.
   [The Finch wrapper](console/src/lib.finch) uses the result to choose a palette.
4. [The Rust adapter](terminal/src/lib.rs) owns a [Ratatui](https://docs.rs/ratatui/0.30.2/ratatui/)
   terminal, its draw callback and input events. Bindgen maps `&str`,
   `Option<String>` and `Result<Screen, String>` and manages the opaque
   screen's lifetime. Finch turns a line into a prompt, command or exit.
   The app imports the local `console` package. Only that package sees the
   two Rust bindings.
5. `Screen::prompt` and `Screen::confirm` are Rust `async fn` exports.
   They read [Crossterm’s event stream](https://docs.rs/crossterm/0.29.0/crossterm/event/struct.EventStream.html).
   The input helper wakes the Finch task when a key arrives. The task can
   park between polls, so the worker can run other code. Finch still calls
   `screen.readLine()` and `screen.confirm(...)` like any other method.
   Dropping a pending read closes its stream. A review drains previously
   queued keys and ignores pasted text before accepting a fresh Y.

## Check the example

```sh
finch test
finch test --release
finch lint --deny-warnings
cargo test --locked --manifest-path terminal/Cargo.toml
```

The Finch tests use `MockHttpTransport` and `MemFs` to check the actual
request bodies, JSON decoding, approvals and writes. Rust tests render
the screen into a test terminal and check key handling and Unicode input.

The [pseudo-terminal test](../../stress/rust_callbacks/terminal) runs the
real adapter through a timeout, a new read, two approval prompts and
terminal restoration. It needs no API key. From this example directory,
run `cd ../../stress/rust_callbacks/terminal && finch build && python3 exercise.py`.
