# `agent_terminal`

The Rust terminal adapter for [Finch Agent](../README.md). Ratatui draws
the interface and Crossterm supplies input events. The Finch application
owns the conversation, tool decisions and network calls.

Follow a prompt from [the binding manifest](../console/finch.toml) to
[`Screen::prompt`](src/lib.rs). The Finch console imports that method as
`readLine`. One task owns the mutable screen. Background workers can
share a `Notifier` to wake the UI without borrowing the screen.

* [Keyboard handling](src/keyboard.rs) separates typed keys and pasted text.
* [Review](src/review.rs) presents a proposed tool action for approval.
* [View](src/view.rs) builds the terminal layout.

Run these checks from the repository root. None needs an OpenRouter key.

```sh
cargo test --locked --manifest-path examples/finch_agent/terminal/Cargo.toml
finch test --manifest-path examples/finch_agent/finch.toml
finch run --manifest-path examples/finch_agent/finch.toml -- --help
```

See [the project walkthrough](../../../guide/src/projects/finch-agent.md)
for a live session and [the binding generator](../../../crates/finch-bindgen/README.md)
when changing the exported surface.
