# Search a fixed file through a Fungi service

This Linux example accepts one JSON tool call. The model can choose only
a literal search term. A trusted host on device A asks the [tool service](../README.md)
on device B to run `cat` and `wc -c` on the approved input. A checks the length
and SHA-256, counts non-overlapping matches and returns a summary. Neither
the term nor model-selected arguments go to B.

Use Python 3.11 or later, disposable nodes with trusted local processes,
and synthetic data. No inference server or model is required.

## Operator setup

1. Build the [experimental Linux CLI](../../README.md#one-local-service-launch-experimental-linux-build).
   Start A normally. On B use `daemon --task-control`. Keep both RPC
   listeners on IPv4 loopback. Use an isolated network, with no public relays.
2. Compare the output of `info id` on the two nodes out of band. Save
   the full peer IDs as `LOCAL` for A and `TARGET` for B. On A run
   `device add b "$TARGET" --addr "$B_ADDRESS"` with B's verified multiaddress.
   On B run `device add a "$LOCAL"`, then `device trust a`. Check
   `device trusted` on B. Before accepting the trust prompt, verify the peer ID
   and every listed host path. Omit unrelated `security allow-path` grants.
   The peer also gets service management rights, including
   stop and replacement. Use a dedicated test peer.
3. On B follow the [service example](../README.md#run-as-a-service-on-an-isolated-linux-node)
   through `service apply`. Use the verified command and a static file
   containing twelve copies of `line` followed by LF, 60 bytes total.
   Mount only the two dedicated directories, restrict writes using host
   permissions and check the approved build and saved service definition.
   The parent has network access and its original mount grants. Do not
   change the tools or input while the example runs.
4. Instead of the startup flag, use [local control](../../README.md#local-control-while-running)
   on B. Run the following commands with operator-reviewed values.

```sh
"$FUNGI" --fungi-dir "$B_NODE" daemon tasks grant "$local_id:$manifest_sha256:$component_sha256"
"$FUNGI" --fungi-dir "$B_NODE" daemon tasks status
"$FUNGI" --fungi-dir "$B_NODE" service inspect tools --verbose
```

Confirm `active`, the expected ID and `child-preopens=none`. Verify the
service on B with the loopback check before accessing it from A.

## Invoke on A

From the repository root, set `FUNGI` and `A_NODE` to absolute paths.
The digest below identifies the 60-byte fixture. Pin a separately verified
digest for other approved test input.

```sh
tool_client() {
    python3 -B crates/runtime/examples/tool-client/client.py \
        --fungi "$FUNGI" --node "$A_NODE" --local "$LOCAL" --target "$TARGET" \
        --sha256 40d9900f69d3a483d9e92eedc592d94168b426849cf73fb58142e154db343a5e "$@"
}
tool_client --capabilities
call='{"name":"search_input","arguments":{"term":"line"}}'
printf '%s\n' "$call" | tool_client
```

Expect `ok` true, 60 bytes, 12 matches and `saved` false. To save a
summary once, choose a private directory outside any service mount on A.

```sh
output=$(mktemp -d)
printf '%s\n' "$call" | tool_client --save-dir "$output"
cat "$output/result.json"
```

Only the derived counts and digest are written, with mode 0600. Use an
absolute path with no symlinks, empty segments, `.` or `..`. The directory
must already exist, belong to the effective UID and have mode 0700.
Existing files are never overwritten. An interrupted write can leave a
partial file. Check it before another attempt. The CLI may also update
ordinary node state such as saved forwards.

## Local model integration

The host supplies the entire argument vector. Expose only the `tools` array
from `--capabilities` to a model. Take one selected function call, preserve
the original JSON object with exactly `name` and `arguments`, and send it
as UTF-8 on stdin followed by EOF. Reject duplicate keys before conversion
if an inference API returns arguments encoded as a JSON string. Never
execute model text or give the model a general command or file interface.
The caller controls invocation count and whether a summary can be saved.

The client checks a 4096-byte call limit, a 1–48 character ASCII literal,
the configured peer IDs, and the live service name, runtime, phase and
single published protocol. It asks the CLI to connect to that entry and
uses only the returned IPv4 loopback address. Each command output and
the input are limited to 65536 bytes. A 60-second client budget covers
stdin, CLI and service I/O. Local file operations, process cleanup and
remote compilation have no hard wall-clock guarantee. Failures return
`ok` false and a nonzero exit code. Never retry against a saved port.

The capability description is local configuration. The remote inspection
cannot attest the component, its permissions or the actual TCP listener.
A forwarded port can be reused or replaced, and loopback provides no
caller authentication. Treat the machines, forwarding processes and
directories as trusted. The digest check only validates the returned data.
Anyone with access to either listener may read the entire file.

## Cleanup and tests

On B run `"$FUNGI" --fungi-dir "$B_NODE" daemon tasks revoke`. Confirm
`inactive` and reject further requests. On A run
`"$FUNGI" --fungi-dir "$A_NODE" service disconnect "tools@$TARGET"`.
The daemon can restore saved access on restart. Retire the disposable
nodes and their trust records after testing.

```sh
python3 -B -m unittest discover -v -s crates/runtime/examples/tool-client
```

The unit tests use CLI fixtures and real loopback sockets. They do not
run an inference engine or a Fungi daemon.
