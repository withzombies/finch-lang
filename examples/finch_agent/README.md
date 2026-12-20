# Finch Agent

Finch Agent is a terminal coding assistant. Ask a model to inspect a
project, edit a file, run a command or split work among subagents.
A Finch task owns the conversation. Other green threads run commands
and make HTTP requests while the Rust terminal accepts input.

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
The first review shows what would go to the model. A later review shows
the proposed replacement. **Type `y` and press Enter** to approve one
action. Enter alone or Esc declines. Pasted answers and extra text
decline the action when you press Enter and stay out of chat. Use Page Up
and Page Down to read a long preview. After quitting, run
`cat "$project/hello.md"` to inspect the result.

With `OPENROUTER_API_KEY` exported, `finch run -- /path/to/project`
opens that directory. Omitting the directory opens the current one.
`OPENROUTER_MODEL` defaults to `openai/gpt-4.1-mini`. Choose a model
with [tool calling](https://openrouter.ai/docs/guides/features/tool-calling).

## Run work in parallel

Try *Start two agents in one response. Ask one to review the example's
README and the other to check the tests. Collect both reports, then tell
me which behaviors lack a test.* Review each task before it starts.
Each agent gets a separate conversation and its own file snapshots.
They share one project directory, so avoid concurrent edits to the same file.

You can also start jobs yourself. Type `/bg printf 'hello world'`,
review the literal arguments and approve. Use `/result 1` if the new
command got ID 1. No model call is needed for either command.

| Input | Effect |
| --- | --- |
| Enter outside a review | Send a prompt. While the main model is busy, queue one follow-up. A later prompt replaces it. |
| `/unqueue` | Discard the follow-up before it runs. |
| `/agent TASK` | Send a task to a new OpenRouter conversation. Its report stays separate from the main conversation. |
| `/bg PROGRAM ARGS` | Review and start a local program. Quotes group words. Shell syntax is never implicit. |
| `/jobs` | List active and recent jobs. The main conversation has ID 0. |
| `/result ID` | Inspect a report or process output locally. |
| `/cancel ID` | Request cancellation. Cancelling a conversation also stops its foreground command. Independent background jobs keep running. |
| `/clear` | Cancel all work and clear local history, results, snapshots and queued prompts. Changes on disk remain. |
| `/help` | List the controls. |
| Esc or Ctrl+U | Clear a draft. Esc during review denies the action. |
| `/quit` or Ctrl+D | Cancel outstanding work and restore the terminal. |

## What leaves the machine

OpenRouter receives your prompts, the active conversation history and
tool descriptions. Approved file contents, listings and command output
can be sent again on later turns. An approved subagent can send its
report back to the main model. The main model can collect or cancel only
background jobs it launched. Local `/agent` and `/bg` jobs stay outside its
transcript. Use a project without secrets and read each preview in full.

**Commands run with your permissions.** The model's `shell` tool displays
the exact script it wants to run with `/bin/sh -c`. A local `/bg` starts a
program with literal arguments. Either kind can modify files outside the
project and use the network. Declining to share output cannot undo the
command. Standard input is closed. The command starts in the project
directory, inherits only `PATH`, `HOME`, `TMPDIR` and `LANG` when set, and
has 60 seconds and 32 KiB of combined output. The app asks separately
before sharing command output with a model.

The four file tools use a directory handle. They refuse symlinks,
paths outside the project, hidden components, `target` and `node_modules`.
Files must be supported UTF-8 source or documentation files up to 32 KiB.
Creating a file requires an unused name. An edit requires a prior read
and a unique match. The agent rechecks the file after approval, then
publishes an atomic replacement. Another process can still change the
file between the check and the replacement.

Each prompt allows up to six model requests with four tool calls per
response. A child can use the file tools and run foreground shell commands.
Only the parent gets `spawn_agent`, `job_result` and `cancel_job`. Up to
eight non-main jobs can run at once. Old completed jobs age out as new
ones start. Use `/clear` if a request exceeds 192 KiB.

## Follow one turn through the bridge

1. [main.finch](src/main.finch) opens a `withScope` for the whole session.
   [session.finch](src/session.finch) sends a message snapshot to a worker
   and immediately returns to the keyboard. [workers.finch](src/workers.finch)
   posts the result to an `Inbox` actor, then wakes the current prompt.
2. [dispatch.finch](src/dispatch.finch) checks which tools this conversation
   can call. A waiting job records a dependency. Other requests keep running.
   [conversation.finch](src/conversation.finch) pairs results with their
   original call IDs, even when workers finish in reverse order.
3. [openrouter.finch](src/openrouter.finch) uses Finch HTTP and typed JSON.
   Optional fields with `= nil` accept omissions. Responses tolerate extra
   metadata. [tools.finch](src/tools.finch) checks arguments strictly using
   the shapes in [definitions.finch](src/definitions.finch).
4. [console/finch.toml](console/finch.toml) imports a function directly
   from [Crossterm](https://docs.rs/crossterm/0.29.0/crossterm/style/fn.available_color_count.html).
   Bindgen exposes `style::available_color_count` as `availableColorCount()`.
   The [Finch wrapper](console/src/lib.finch) uses it to choose a palette.
5. The [Rust adapter](terminal/src/lib.rs) owns the Ratatui frame and the
   Crossterm event stream. Rust `async fn` exports appear as ordinary Finch
   calls. A worker can wake the terminal through a `Notifier`. Only the input
   task owns the screen and approves actions. A completion during a review
   waits until the review ends.

## Check the example

Run from this directory. The tests use local fixtures and require no API key.

```sh
finch fmt --check
finch lint --deny-warnings
finch test
finch test --release
cargo test --locked --manifest-path terminal/Cargo.toml
```

The [worker tests](src/jobs_tests.finch) block the first child until the
second child has used a file tool and returned a report. The [terminal
tests](../../stress/README.md) exercise real key input, approvals, background
processes and terminal restoration with networking disabled for the agent.
