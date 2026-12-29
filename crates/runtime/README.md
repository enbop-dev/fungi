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

## One local service launch (experimental Linux build)

This experiment requires Linux with `openat2`, `pidfd_open`, sealed memfd
files and a worker that can open its parent's `/proc/<pid>/fd` entries.
Build the examples above and use an isolated node owned by the local operator.

```sh
cargo build --locked -p fungi --features experimental-service-tasks
```

Add the following requirement inside the service's existing `run` section.

```yaml
permissions:
  tasks: true
```

This declaration alone does not authorize a launch. Apply the Wasmtime
service and leave it stopped. For the startup flag, shut down its daemon.
In the node's `services/<local-id>/` directory, check the instance in
`service.yaml` and confirm that `state.json` has the same ID and desired
state `stopped`. Inspect the saved manifest, including environment, arguments,
TCP access and every mount. Review the parent component against a trusted
build. Use the SHA-256 of the exact saved YAML and the SHA-256 of the approved
binary staged at `artifacts/services/<local-id>/component.wasm`. Do not
automatically approve whatever happens to be present on disk.

```sh
target/debug/fungi --fungi-dir "$node" daemon \
  --start-with-tasks "$local_id:$manifest_sha256:$component_sha256"
```

For tools that only need streams, add `--no-task-preopens` to this
daemon invocation. This choice belongs to the local operator. It is not
a manifest field or a guest argument. It applies only to that launch.
Include it on each new approval to keep child filesystems isolated.

Using this startup flag requires restarting the entire node. An invalid grant can
prevent daemon startup. Each invocation authorizes just one service for one
launch. Starting the daemon again with the flag creates a fresh grant.
Run it manually and keep it out of restart scripts and permanent configuration.

The hashes are public identifiers for reviewed inputs.
Authority comes from starting the daemon under the local account with
the node lock held. Neither the TCP RPC interface nor service-control grants
tasks. A manifest's `run.args` only supplies guest arguments.

The launcher checks the canonical saved manifest and snapshots the staged
parent (up to 64 MiB). Use absolute, symlink-free host directories and named
guest mounts such as `/demo`. The existing host path policy still applies.
The mounted directories are pinned but their **contents remain mutable**.
By default, any readable compatible command in those directories can run with all
their write permissions. Use dedicated directories with trusted writers.
A parent with a published TCP endpoint keeps its existing network access.
The task host does not pass those network grants, environment or tasks
capability to children.

Check `service inspect` and `service logs` for actual startup. A successful
spawn does not imply endpoint readiness. The persisted intent stays stopped
even when a peer repeats start on the live instance. Stop, replacement, exit
or daemon shutdown ends this launch. A subsequent ordinary start has no
grant. A peer trusted for service control retains its existing management
rights, including stop and replace.

### Local control while running

Alternatively, start the node once with an owner control socket. Use a
dedicated Linux account, an absolute node directory it owns (mode 0700
recommended, no group or other write access), and trusted local storage.
The socket is absent by default. The flag conflicts with `--start-with-tasks`.

```sh
target/debug/fungi --fungi-dir "$node" daemon --task-control
```

In another terminal, apply the service and review the exact same three
inputs as above. Each `grant` starts one worker and always disables child
preopens. The parent keeps its mounts, including write permissions.

```sh
owner() { target/debug/fungi --fungi-dir "$node" daemon tasks "$@"; }
owner status
owner grant "$local_id:$manifest_sha256:$component_sha256"
owner status
owner revoke
```

Only one grant can be active. Status reports `inactive`, `active` or
`stopping` for the worker. Check application readiness separately. Revocation
stops the current worker, including its tasks, without restarting the node.
Normal stop, replacement, exit or daemon shutdown also consumes the grant.
Each new launch needs an explicit grant. The socket has no saved approvals.
If a command loses its reply, check status before retrying.

This control uses a Linux abstract Unix socket. Both ends check the peer's
kernel credentials against the effective UID. **Every process under that
account is trusted**. Do not expose the socket through a proxy. The daemon
must be polling `FungiDaemon::wait` for commands to run. Its network RPC
and peer interfaces cannot grant tasks. This does not authenticate local
TCP clients of the service or restrict existing peer management rights.

The [loopback example](examples/parent/src/bin/task-echo.rs) reads `PORT` and
runs only `/demo/task-example-child.wasm`. It accepts one connection at a time
and echoes four-byte frames ending in a newline. It has no application-level
authentication or timeout. Use it only in an isolated test.

After building both examples above, run the Linux lifecycle check explicitly.
It uses `ps` from procps and creates three temporary nodes, including an
untrusted peer. With
`CHECK_ISOLATION` set, the example also checks a child's denied loopback
connection and rejected task import before accepting requests. In this test
mode a first frame of `bye\n` ends the example normally.

```sh
FUNGI_TEST_GUESTS="$guests" cargo test --locked -p fungi --features experimental-service-tasks \
  --test cli_smoke -- --ignored --exact service_tasks::one_shot_service_lifecycle
```

The launcher runs the approved root command as a managed task in its own
worker process. On `service stop`, replacement or orderly daemon shutdown,
it withdraws that launch's listeners and requests cancellation via SIGTERM
using the worker's pidfd. The worker waits for the root task to finish
cancelling. Dropping the root store requests cancellation of its children.
The daemon kills and reaps a worker that does not exit within one second,
including a guest that cannot yield. A daemon crash still triggers the
worker's parent-death signal. Ordinary services keep their existing launcher.

The experimental launcher retires its published listeners on worker exit.
This cleanup is asynchronous. Wait for shutdown before reusing the port.
Ordinary services with running intent can retain their forwarding rules after
guest exit. Explicitly stop those services before reusing their ports.
