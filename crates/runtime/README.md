# Fungi Runtime

`fungi run --tasks` grants a WASI component the experimental
[`fungi:runtime/tasks@0.1.0`](wit/deps/fungi-runtime/tasks.wit) interface.
Place the flag before the component path. The [CLI](../../fungi/src/commands/fungi_run.rs)
registers the interface in Wasmtime before instantiating the parent.

## Run the example

Run these commands from the repository root with a Rust toolchain that provides
both WASI targets. The examples use a separate Cargo workspace. The paths below
assume Cargo's default target directories.

```sh
rustup target add wasm32-wasip2 wasm32-wasip3
cargo build --locked -p fungi
cargo build --locked --manifest-path crates/runtime/examples/Cargo.toml --release --target wasm32-wasip2 -p task-example-child
cargo build --locked --manifest-path crates/runtime/examples/Cargo.toml --release --target wasm32-wasip3 -p task-example-parent

guests=crates/runtime/examples/target
target/debug/fungi run --tasks --dir "$guests/wasm32-wasip2/release::/demo" \
  "$guests/wasm32-wasip3/release/task-example-parent.wasm"
# /demo/task-example-child.wasm hello
```

The [WASIp3 parent](examples/parent/src/main.rs) starts a [WASIp2 command](examples/child/src/main.rs).
Host and parent bindings share the [same WIT world](wit/world.wit).

## Contract

- **Authority.** The parent can start any compatible command it can read under
  its WASI preopens. The [loader](src/tasks/loader.rs) uses the most specific
  matching preopened directory handle. By default, children inherit **all**
  parent directory grants, including write access. Each child gets its own
  Store, arguments and stdio. Parent environment variables, network grants and the task interface
  stay with the parent.
- **No child preopens.** Add `--no-task-preopens` alongside `--tasks` to
  deny directory access to **every** child. The host still loads commands
  through the parent's preopens and checks each file on every spawn. The
  child receives a fresh WASI context with no preopened directories, no
  inherited working directory and no parent environment. The parent can
  still pass file contents through arguments and streams. This setting
  does not restrict the parent or pin the contents of mutable mounts.
- **Paths.** Pass an absolute guest path with nonempty segments, excluding
  `.`, `..`, backslashes and NUL. The child receives that path as `argv[0]`
  followed by the supplied arguments. Omitted stdin starts at EOF.
- **Lifetime.** Awaiting `spawn` returns a task handle and two bounded byte
  streams. Drain, forward or drop both outputs while the child runs. Calling
  `cancel()` or dropping the handle requests cancellation. Repeated calls to
  `wait().await` return the same final status, including nonzero exit codes.
- **Execution.** The [host](src/tasks/mod.rs) schedules tasks in the same
  process. Up to 16 slots per parent cover loading and live handles, including
  completed tasks until released. The [loader](src/tasks/loader.rs) accepts
  authorized components up to 64 MiB. Children share a separate engine per parent.
  Each run gets 200 million fuel units and a 64 MiB limit per linear memory.
  CLI execution budgets apply to the parent independently.
- **Compilation cache.** Each spawn reopens the command under the parent's
  preopens and reads it before looking up its length and SHA-256 digest.
  The [execution layer](src/execution/command.rs) reuses only compiled components.
  Each parent queues reads and compilation one at a time. Children can run
  concurrently. The in-memory LRU holds up to four components and 64 MiB of
  mapped images per parent. Larger images bypass the cache. Compiler memory,
  metadata and images held by active commands can increase total memory use.

## Check the contract

The [test component](examples/parent/src/bin/contract.rs) checks filesystem
inheritance across mounts, environment isolation, path errors, arguments, a
160 KiB stdio round trip, nonzero exit, traps, repeated waits and cancellation.
It also passes one child's stdout directly to the next child's stdin. The
parent sends 160 KiB of binary data while draining the final output and both
error streams. A second run checks that cancelling the producer delivers EOF
to the consumer even while the parent keeps the producer's stdin open.
The deliberate child trap logs a failure on the host before the final success message.

```sh
data_dir=$(mktemp -d)
printf 'shared input\n' > "$data_dir/input.txt"
target/debug/fungi run --tasks --dir "$guests/wasm32-wasip2/release::/demo" \
  --dir "$data_dir::/data" --env PARENT_ONLY=yes \
  "$guests/wasm32-wasip3/release/contract.wasm"
# task contract passed
```
