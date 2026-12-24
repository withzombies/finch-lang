# Run the Finch examples

Run these commands from the repository root. If you just updated Finch,
`./scripts/install-finch.sh` refreshes the tools and matching runtime.
It checks both ways of building a program in a temporary directory.

```sh
finchc run examples/hello_42.finch
finch run --manifest-path examples/workspace_demo/finch.toml -p pulse_hub
```

The first command prints `42`. Use **`finchc` for a single file** and
**`finch` for a package**. A package's `finch.toml` tells the compiler
about its other modules and Rust dependencies. You can also change into
the package directory and run `finch test` or `finch run` there.

## Standalone programs

Pick a file and run `finchc run examples/NAME.finch`. Add `--release`
for an optimized build. These programs work locally. The three socket
examples start their own servers on loopback.

| File | What to look for |
| --- | --- |
| [hello_42](hello_42.finch) | A native executable that adds two numbers. |
| [travel_quote](travel_quote.finch) | Sequential and parallel quotes agree. A missing hotel becomes a typed error. |
| [actor_and_locks](actor_and_locks.finch) | An actor updates a directory. Shared counters and locks protect smaller operations. |
| [report_service](report_service.finch) | A failed lookup cancels the other task and returns its connection to the pool. |
| [greenthread_fanout](greenthread_fanout.finch) | Hundreds of workers update shared collections and transfer balances. Check the total. |
| [collections_and_traits](collections_and_traits.finch) | Generic and dynamic dispatch, Unicode text, maps and sets. |
| [lazy_ranges](lazy_ranges.finch) | Taking five squares pulls just five inputs from a million possible values. |
| [stream_pipeline](stream_pipeline.finch) | Combine, merge, transform and stop streams early. |
| [regex_builder](regex_builder.finch) | Read platform names from release archives with a pattern string and a builder. |
| [json_and_tiny](json_and_tiny.finch) | Two encoders and a set of deliberately invalid inputs. Look for errors on unknown and duplicate keys. |
| [scoped_copy](scoped_copy.finch) | A short limit leaves the previous file intact. An exact fit replaces it. |
| [watch_changes](watch_changes.finch) | Listen for a change to a temporary file, then close the subscription. |
| [command_pipeline](command_pipeline.finch) | Keep metacharacters in a literal argument and catch a deliberately failed first stage. |
| [process_stream](process_stream.finch) | Count 2 MiB from `dd` as chunks arrive. Set `FINCH_LARGE_STREAM=1` for 128 MiB. |
| [tcp_ping_pong](tcp_ping_pong.finch) | A client and server exchange messages, then two readers demonstrate independent file positions. |
| [kv_network_server](kv_network_server.finch) | Several TCP clients share a single key-value store. |
| [http_json_microservice](http_json_microservice.finch) | HTTP clients submit JSON, query statistics and test invalid requests. |

[The DNS racer](doh_dns_racer.finch) contacts public resolvers on a normal
run. Its tests use binary responses from a local mock and a controlled clock. You can inspect the options
and exercise the tests offline.

```sh
finchc run examples/doh_dns_racer.finch -- --help
finchc test examples/doh_dns_racer.finch
```

`finchc test` also runs the tests in `collections_and_traits.finch`,
`json_and_tiny.finch` and `stream_pipeline.finch`.

## Projects

| Directory | First command | What it exercises |
| --- | --- | --- |
| [workspace_demo](workspace_demo) | `finch test --workspace --manifest-path examples/workspace_demo/finch.toml` | Two libraries, a package with two binaries and integration tests. |
| [rust_interop_demo](rust_interop_demo) | `finch run --manifest-path examples/rust_interop_demo/finch.toml` | Import selected functions from a local Rust crate. |
| [web_archiver](web_archiver) | `finch test --manifest-path examples/web_archiver/finch.toml` | Download concurrently, rewrite links and save a manifest. The tests supply the pages. |
| [websocket_chat](websocket_chat) | `finch test --manifest-path examples/websocket_chat/finch.toml` | A WebSocket server and client for one chat room. An actor tracks the members. |
| [finch_agent](finch_agent) | `finch test --manifest-path examples/finch_agent/finch.toml` | Run worker jobs against a test transport. The interactive app requires an OpenRouter key. |

To chat, start the server in one terminal and join from two others. A client
with messages says them and leaves. A client without any stays and listens.

```sh
finch run --manifest-path examples/websocket_chat/finch.toml --bin chat_server
finch run --manifest-path examples/websocket_chat/finch.toml --bin chat_client -- ada
finch run --manifest-path examples/websocket_chat/finch.toml --bin chat_client -- bo "hello" "goodbye"
```

The agent's first build may download Rust dependencies from Cargo.
Read the [archiver walkthrough](../guide/src/projects/website-archiver.md)
or follow [one turn of the terminal agent](../guide/src/projects/finch-agent.md).

## If even the first example fails

Check the binaries your shell selected with `command -v finch finchc`.
If you set `FINCH_RT_LIB` for a different checkout, that override takes
priority over the installed library, and the compiler refuses it. Try `env -u FINCH_RT_LIB finchc run examples/hello_42.finch`
to test the automatic search without changing the rest of your shell.
See the [installation guide](../guide/src/getting-started.md) for build
requirements and supported targets.
