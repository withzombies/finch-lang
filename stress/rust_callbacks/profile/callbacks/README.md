# Rust adapter for the runtime profiler

The [Finch driver](../src/main.finch) imports [these functions](src/lib.rs)
through the [package manifest](../finch.toml). The executable supplies
the host calls for [`finch-runtime`](../../../../crates/finch-runtime/README.md).

`notify` and `external` hold borrowed Finch text and a thread-local value
across a suspension. Only an owned wake handle and a flag cross to the
helper thread. `suspend` saves one waker for `late` to fire after cancellation.
Run one such pair at a time in each process. The drop check also verifies
that the borrowed text was still valid on the original thread.

Run both the direct and asynchronous paths from the repository root.

```sh
python3 -I scripts/profile-runtime.py --no-trace --suite futures
python3 -I scripts/profile-runtime.py --no-trace --case late --case mixed
```

The [case list](../README.md) explains which operations use the blocking
pool and how to compare their thread counts.
