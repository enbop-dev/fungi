# Loopback tool service

[tool-service](parent/src/bin/tool-service.rs) is a WASIp3 command that launches
a fixed WASIp2 uutils component using the [task interface](../README.md). It
listens on `127.0.0.1:$PORT` and handles one connection at a time.

Use an isolated test node with trusted local processes and synthetic data.
The listener has **no authentication**. Anyone who can reach it can read the
entire input file. Do not forward it to untrusted clients. The parent receives
network access. Use `--no-task-preopens` with standalone `fungi run` to keep
directory access with the parent. The parent sends input on stdin.
Omitting this flag on the CLI gives the child both grants, including writes.
The daemon always withholds child preopens for a task service.
Keep the mounts small, static and under the operator's control. The guest
checks for a regular file but cannot protect against concurrent host
replacement of either file.

## Run locally

Build the CLI and install the Rust WASI targets as in the
[runtime example](../README.md). Set `COREUTILS` to a verified WASIp2
`coreutils.wasm` multicall command with echo, cat, head and wc. Run from
the repository root with a free loopback port.

```sh
cargo build --locked --release --target wasm32-wasip3 \
  --manifest-path crates/runtime/examples/Cargo.toml -p task-example-parent --bin tool-service
demo=$(mktemp -d)
mkdir "$demo/tools" "$demo/data"
cp "${COREUTILS:?set COREUTILS to the verified WASIp2 component}" "$demo/tools/coreutils.wasm"
printf 'line\n%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 > "$demo/data/input.txt"
target/debug/fungi run --tasks --no-task-preopens -Sinherit-network --env PORT=18442 \
  --dir "$demo/tools::/tools" --dir "$demo/data::/data" \
  crates/runtime/examples/target/wasm32-wasip3/release/tool-service.wasm
```

In another terminal, check successful commands and denials with Python 3.
Stop the server with Ctrl-C when done.

```python
import socket

def request(line):
    with socket.create_connection(("127.0.0.1", 18442), timeout=60) as client:
        client.sendall(line + b"\n")
        with client.makefile("rb") as response:
            return response.read(65536 + 16)

for line, expected in [
    (b"echo hello world", b"hello world\n"),
    (b"cat input.txt", b"line\n" * 12),
    (b"head input.txt", b"line\n" * 10),
    (b"wc input.txt", b"60\n"),
]:
    assert request(line) == f"OK {len(expected)}\n".encode() + expected
for line in [b"sh", b"echo -n", b"echo $(id)", b"cat ../input.txt", b"wc /tools/coreutils.wasm"]:
    assert request(line) == b"ERR denied\n"
```

## Wire format

Send one LF-terminated line of up to 512 bytes including LF. Keep the write
side open until the response arrives. The only commands are those shown
above. Echo takes one literal argument starting with an ASCII letter or digit
and containing only ASCII letters, digits, spaces and `.,_-`. File commands
always read `/data/input.txt`. Head returns the first ten lines. The service
runs wc with a fixed `-c` to count bytes. There is no shell expansion.

A successful response is `OK <decimal length>\n` followed by that many raw
bytes. Input file, stdout and stderr are each limited to 64 KiB. Errors use
`ERR <code>\n` with `denied`, `limit`, `input`, `spawn`, `child`, `io` or
`timeout`. Nonzero exits and diagnostics fail the request without exposing
stderr. The initial request has a five-second deadline. Once spawn returns,
the guest checks for disconnects and a ten-second execution deadline about
every 100 ms. Dropping the task requests cancellation. File reads and
component compilation precede this execution deadline.

## Run as a service on an isolated Linux node

Use the [experimental service launcher](../README.md#task-services-on-linux).
Stop the local example before reusing its port. Create dedicated `tools` and
`data` directories under the test node's `appdata` directory and copy only
the verified command and synthetic input into them. Restrict writes using
host permissions. Replace the paths in this example with absolute paths
without symlinks. Save it as `tools.fungi.md`.

```yaml
---
fungi: service/v1
id: tools
run:
  provider: wasmtime
  permissions: { tasks: true }
  source: { file: /absolute/path/to/tool-service.wasm }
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

Start the test daemon with `--task-control`. In another terminal run:

```sh
target/debug/fungi --fungi-dir "$node" service apply tools tools.fungi.md
target/debug/fungi --fungi-dir "$node" service start tools
target/debug/fungi --fungi-dir "$node" service inspect tools
```

The daemon pins the parent and mount directories, not the contents of
`coreutils.wasm` or the input. Check the service logs and repeat the Python
check on that node. Use `service stop tools` after testing. Only allow peers
you trust with the data and service management.

## Call from a local tool host

The [structured search client](tool-client/README.md) uses a fixed peer,
an approved input digest and an optional local report. Its single tool
accepts a literal term. It needs no inference server.

## Explore shell pipelines

The separate [Brush example](brush-shell/README.md) demonstrates a restricted
Bash grammar and multi-stage WASI pipelines. Keep it separate from the
structured client, which accepts only a literal search term.

Open the [browser terminal](brush-terminal/README.md) to run the same
pipelines over a Fungi web service using a local copy of xterm.js.
