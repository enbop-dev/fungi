# Brush pipelines on WASI Tasks

This standalone WASIp3 example uses [Brush's MIT-licensed parser](https://crates.io/crates/brush-parser/0.5.0)
for Bash syntax, including words, assignments, redirections and pipelines. A
restricted evaluator checks the entire tree before doing I/O. It starts a
WASIp2 uutils task per stage and passes each stdout stream directly to the
next stdin via [Fungi Tasks](../../README.md). It never runs a host shell,
searches PATH or loads shell profiles.

Use disposable nodes, trusted peers and synthetic files. **The TCP listener
has no authentication.** Anyone who can reach it can read both files and
create the result. The parent gets the mounted directories and, in TCP mode,
network access. Keep the mounts private and static. The service checks for
regular input files and creates output exclusively, but cannot guard against
a host concurrently replacing files or the tool. Never mount personal data.

## Run one line

From the repository root, build Fungi as in the [runtime guide](../../README.md).
Set `COREUTILS` to a verified WASIp2 `coreutils.wasm` multicall command with
echo, cat, head and wc (for example, uutils 0.13.0). These paths assume
Cargo's default target directories.

```sh
example=crates/runtime/examples/brush-shell
cargo test --locked --manifest-path "$example/Cargo.toml"
cargo build --locked --manifest-path "$example/Cargo.toml" --release --target wasm32-wasip3
shell="$example/target/wasm32-wasip3/release/brush-shell.wasm"
demo=$(mktemp -d)
mkdir "$demo/tools" "$demo/data"
cp "${COREUTILS:?set COREUTILS}" "$demo/tools/coreutils.wasm"
printf 'alpha beta\ngamma delta\nomicron lambda\n' > "$demo/data/input.txt"
printf '%s\n' 'cat < input.txt | head -n 2 | wc -l' |
  target/debug/fungi run --tasks --no-task-preopens \
    --dir "$demo/tools::/tools" --dir "$demo/data::/data" "$shell"
# 2
```

Without `PORT`, the guest reads one LF-terminated line on stdin, prints
the result and exits. Keep `--no-task-preopens` so only the parent opens
files. Omitting it gives every child both directory grants.

## Run as a service

On an isolated Linux node built with `--features experimental-service-tasks`,
start the daemon with `--task-control`. This enables task services node-wide.
Only use trusted service managers. Place fresh copies of the two directories
above under the serving node's `appdata`. Substitute absolute paths without
symlinks in `brush.fungi.md` and use a free loopback port.

```yaml
---
fungi: service/v1
id: brush
run:
  provider: wasmtime
  permissions: { tasks: true }
  source: { file: /absolute/path/to/brush-shell.wasm }
  env: { PORT: "18442" }
  mounts:
    - { from: /absolute/node/appdata/tools, to: /tools }
    - { from: /absolute/node/appdata/data, to: /data }
publish:
  main:
    tcp: { port: 18442 }
    client: { kind: raw }
---
```

On the serving node, run `fungi service apply brush brush.fungi.md` and
`fungi service start brush`. Child tasks get no directory preopens. On a
paired test node where the serving peer is named `b`, run
`fungi service connect brush@b/main --local-port 18443`. Check that the
forwarded port is ready, then run `python3 "$example/smoke.py" 18443` from
the repository root. This creates `result.txt` once. Stop the service with
`fungi service stop brush` before resetting the fixture.

For a single-node check, set `--env PORT=18442 -Sinherit-network` before the
component path in the `fungi run` command above and omit the stdin pipe.
Run `python3 crates/runtime/examples/brush-shell/smoke.py 18442` in another
terminal. Stop the listener with Ctrl-C.

## Limits and protocol

- One ASCII line (256 bytes including LF, up to 16 Brush tokens) per TCP
  connection. Keep the write side open until the reply. Requests run serially.
- One optional scalar assignment followed by `;`, then one to three stages.
  Single quotes preserve text and double quotes permit `$NAME` from that
  assignment. Expansions stay one argument, with no splitting or globbing.
  No inherited variables, command substitution, loops or background jobs.
- Commands are `echo` (first stage, no options), `cat`, `head` (optional
  `-n 1` through `-n 99`), and `wc` (optional `-c`, `-l` or `-w`).
  Use `< input.txt` or `< result.txt` on the first filter, or give the first
  `cat` one of those names. Otherwise the first task receives EOF.
  Only `> result.txt` on the last stage can write, after successful execution.
  It never overwrites and is not transactional on disk errors or disconnects.
- Success is `OK <byte count>\n` followed by raw output. All stages must exit
  zero without diagnostics. Errors use `ERR <reason>\n`, including `exit N`
  for nonzero task exits. File input, final output and each stderr are
  limited to 4096 bytes. A client has five seconds to send the line.
  After file input and task startup, the guest checks for disconnects and a
  ten-second execution timeout roughly every 100 ms. Dropping unfinished
  task handles requests cancellation.
