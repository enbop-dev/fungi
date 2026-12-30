# Fungi Brush terminal

A WASIp3 command serves one xterm.js page on loopback. Each entered line
uses the [Brush pipeline evaluator](../brush-shell/README.md#limits-and-protocol)
and fresh WASIp2 uutils tasks. This is a restricted line terminal. There
is no host shell, PTY, login, interactive child stdin or persistent shell
state. Variables are local to one line. Files are shared by all clients.

Use disposable, isolated test nodes and synthetic data. Review the
[task service permissions](../../README.md#task-services-on-linux) first.
**Anyone who can reach this listener with a native client can run the
allowed commands.** Keep the daemon RPC endpoint private and trust only
service managers. Browser origin checks prevent other websites from
submitting commands. They do not authenticate local processes.

## Build

From the repository root with Python 3 and Rust's `wasm32-wasip3` target:

```sh
example=crates/runtime/examples/brush-terminal
python3 "$example/prepare.py"
cargo test --locked --manifest-path "$example/Cargo.toml"
cargo build --locked --release --target wasm32-wasip3 --manifest-path "$example/Cargo.toml"
```

Preparation downloads [@xterm/xterm 6.0.0](https://www.npmjs.com/package/@xterm/xterm/v/6.0.0)
and [@xterm/addon-fit 0.11.0](https://www.npmjs.com/package/@xterm/addon-fit/v/0.11.0).
It verifies both npm SHA-512 digests and embeds their MIT notices, scripts
and CSS in the generated page. Re-run preparation after changing HTML or JS.
The compiled component serves all resources itself.

## Connect

1. On the serving Linux test node, run the experimental build with
   `fungi daemon --task-control`. Prepare fresh dedicated `tools` and
   `data` directories under the node's `appdata`, with only a verified
   WASIp2 `coreutils.wasm` and a short `input.txt` as in the
   [Brush example](../brush-shell/README.md#run-one-line). Keep the tools
   and input protected from writes and allow creation of `data/result.txt`.
2. Copy [the manifest](terminal.fungi.md.in) to `terminal.fungi.md`.
   Replace `@COMPONENT@` with the absolute path to
   `brush-terminal/target/wasm32-wasip3/release/brush-terminal.wasm`,
   `@TOOLS@` and `@DATA@` with the two absolute directory paths and both
   `@PORT@` values with the same free port above 1023. Avoid symlinks.
   Run `fungi service apply terminal terminal.fungi.md` and
   `fungi service start terminal`.
3. On a trusted test client where the serving node is named `b`, run
   `fungi service connect terminal@b/main --local-port 18443`. Open
   `http://127.0.0.1:18443/` in a clean browser profile. Use a fresh port
   if the browser previously trusted other content at that origin.
4. Enter the lines below. The last read prints `2` for a fixture with at
   least two complete lines. Repeating the write reports `[output]` and
   leaves the file untouched. Stop the worker on the serving node with
   `fungi service stop terminal`.

```sh
NAME=Fungi; echo "hello $NAME"
cat input.txt
cat < input.txt | head -n 2 | wc -l > result.txt
cat result.txt
cat ../input.txt
exit
```

Up and Down recall up to 50 lines in this page. Ctrl+C clears input or
aborts the current HTTP request. The server checks for disconnection after
task startup and while waiting, then drops outstanding task handles.
Cancellation can race completion and does not interrupt compilation or
roll back a write. `exit` disables input in this tab. Reload for a fresh
prompt. Output shows printable ASCII and newlines, replacing other
characters with `?` to suppress terminal control sequences.

The listener accepts one HTTP/1.1 request per connection with up to 8192
bytes and a five-second read deadline. `GET /` serves the page. `POST /run`
requires a matching loopback Host and Origin, `X-Fungi-Terminal: 1`,
`Content-Type: text/plain` and a 1–255 byte command without a newline.
Cross-origin resource sharing and embedding in frames are disabled. HTTP 200 carries stdout and 422 carries a
short error, including `exit N` for a nonzero child exit. See the linked
evaluator for execution limits.
