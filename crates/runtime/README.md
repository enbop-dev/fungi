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

## Task services on Linux

The experimental build adds a **node-wide** switch. It lets every caller
who can already deploy and start services, including trusted management
peers, run a Wasmtime service with child tasks. The TCP control API is
unauthenticated. Use an isolated test node with a private RPC listener,
trusted local processes and only trusted management peers. Loopback alone
does not authenticate a caller. Do not expose or forward the RPC listener.

Build the examples above, then start the daemon in a separate terminal.
Linux needs `openat2`, pidfds, sealed memfds and access to the daemon's
`/proc/<pid>/fd` entries from its worker.

```sh
cargo build --locked -p fungi --features experimental-service-tasks
target/debug/fungi --fungi-dir "$node" daemon --task-control
```

Request tasks in the service file's existing `run` section:

```yaml
run:
  provider: wasmtime
  permissions:
    tasks: true
  # Keep the service's source, mounts, arguments and environment here.
```

Use the normal commands in another terminal. The switch never enables
task imports for a service that omits the declaration. Without the switch,
a service requesting tasks cannot start. Stop a running ordinary service
before changing it to request tasks.

```sh
target/debug/fungi --fungi-dir "$node" service apply tools tools.fungi.md
target/debug/fungi --fungi-dir "$node" service start tools
target/debug/fungi --fungi-dir "$node" service inspect tools
target/debug/fungi --fungi-dir "$node" service stop tools
```

- **Restart.** Start records the usual running intent. Restarting without
  the switch leaves such a service inactive and unpublished. Starting the
  node again with the switch can restore it. Use `service stop` to clear
  that intent. Removing a peer's trust blocks new calls from that peer.
  It does not stop a deployed service or tear down all existing sessions.
- **Access.** The parent keeps its normal mounts, including writes, and
  its existing network access. Use absolute symlink-free paths and named
  guest mounts. Each launch snapshots the staged parent (up to 64 MiB)
  and pins the directories. Their **contents can still change**. The parent
  can load any readable compatible command under its mounts. Children
  always start without preopens, parent environment, network or nested
  task imports. They can receive arguments and data through streams.
- **Lifetime.** Up to four task services run at once on the node. Each parent
  has a separate supervised worker process. Stop, replacement and exit retire that worker's listeners.
  Stop requests cancellation and escalates after one second. A successful
  start does not guarantee application readiness. Check logs and make an
  application request. The per-parent limits above are not a system-wide
  CPU or memory quota.

The [echo fixture](examples/parent/src/bin/task-echo.rs) checks both
child isolation and task cancellation using a trusted and an untrusted
client. Run this test with procps installed and the examples built:

```sh
FUNGI_TEST_GUESTS="$guests" cargo test --locked -p fungi --features experimental-service-tasks \
  --test cli_smoke -- --ignored --exact service_tasks::task_service_lifecycle
```
