# Fungi WASI shell service

The service runs a persistent Brush shell in a dedicated worker process. Trusted clients connect through Fungi and share a shell session and its writable `/work` directory. The HTTP handler and Brush are WASIp3 components. Each allowed uutils invocation runs in a fresh WASIp2 store with standard streams and no filesystem or network access.

## Build and test

On Linux x86-64, install the Fungi build prerequisites, Rust 1.100.1 with the `wasm32-wasip3` target, Python 3.12, and `patch`. Set `UUTILS_WASM` to the absolute path of the official WASIp2 `coreutils.wasm` from the [uutils 0.12.0 release](https://github.com/uutils/coreutils/releases/tag/0.12.0). Provisioning verifies the component digest.

From the repository root, build the binaries and components and run the two-node scenario:

```sh
cargo build --locked -p fungi -p fungi-lab
cd experiments/wasi-shell-service
python3 shell/prepare.py
cargo build --locked --release
cargo build --locked --release --manifest-path shell/Cargo.toml --target wasm32-wasip3
cargo build --locked --release --manifest-path http/Cargo.toml --target wasm32-wasip3
python3 scenario.py --fungi ../../target/debug/fungi --lab ../../target/debug/fungi-lab \
  --worker target/release/fungi-shell-worker \
  --shell shell/target/wasm32-wasip3/release/fungi_shell_session.wasm \
  --http http/target/wasm32-wasip3/release/fungi_shell_http.wasm --uutils "$UUTILS_WASM" --check-deadline
```

## Run the packaged service

In the unpacked Linux x86-64 package, verify the files with `sha256sum -c SHA256SUMS`. Run `./run-lab` for the automated scenario or `./run-lab --manual` for an interactive session. The latter prints a client URL and token file path. Set `CLIENT_URL` and `TOKEN_FILE` to those values in another terminal. Press Enter in the lab terminal to stop both nodes.

```sh
python3 client.py "$CLIENT_URL" "$TOKEN_FILE" term
python3 client.py "$CLIENT_URL" "$TOKEN_FILE" catalog
printf '%s\n' '["wc",["-c"],"hello"]' | python3 client.py "$CLIENT_URL" "$TOKEN_FILE" argv
```

The terminal accepts line-oriented input. Ctrl-D closes stdin and Ctrl-C requests cancellation of the foreground tool. Use `term --id "$RUN_ID"` to resume an interactive run. For scripted writes, save a run ID before submitting so a lost response can be retried with the same ID and input:

```sh
RUN_ID=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
printf '%s\n' 'printf "reviewed\n" >> review.log' | python3 client.py "$CLIENT_URL" "$TOKEN_FILE" submit --id "$RUN_ID"
python3 client.py "$CLIENT_URL" "$TOKEN_FILE" status --id "$RUN_ID"
```

If a run returns `unknown` after a worker interruption, inspect the workspace before issuing another write. A service retains up to 1,024 run records. Deleting a record removes its deduplication history.

## Install on a node

Use a dedicated Fungi identity for the trusted caller. Fungi trust can also grant service management access. Start the daemon using the Fungi binary from this build and install the matching worker beside it. From the package directory, set `FUNGI_DIR` to the initialized node's absolute directory and choose a free loopback port:

```sh
python3 provision.py --home "$FUNGI_DIR" --port 18731 \
  --shell components/shell.wasm --http components/http.wasm --uutils components/coreutils.wasm
bin/fungi --fungi-dir "$FUNGI_DIR" service apply wasi-shell "$FUNGI_DIR/shell-service/shell.fungi.md" --dry-run
bin/fungi --fungi-dir "$FUNGI_DIR" service apply wasi-shell "$FUNGI_DIR/shell-service/shell.fungi.md" --start --yes
bin/fungi --fungi-dir "$FUNGI_DIR" service logs wasi-shell --tail 20
```

Once the worker logs its listening address, run `fungi service connect wasi-shell@SERVER_PEER_ID api` on the trusted client. Use the returned port and supply the service token through a private channel.

## Upgrade and recover

Use a separate binary directory per managed node. Set `INSTALLED_FUNGI` to the executable used by the running daemon. Finish active commands before upgrading. A restart creates a fresh shell session and preserves the workspace, token and run records.

```sh
sha256sum -c SHA256SUMS
python3 release.py upgrade --home "$FUNGI_DIR" --fungi "$INSTALLED_FUNGI" --package "$PWD"
python3 release.py rollback --home "$FUNGI_DIR" --fungi "$INSTALLED_FUNGI"
```

Use `release.py recover` with the same `--home` and `--fungi` after an interrupted upgrade. To exercise an upgrade and rollback on temporary nodes, use `./run-lab --previous-package /absolute/path/to/unpacked-package --check-deadline`.

## Execution limits

One evaluation can run at a time per service. A concurrent evaluation returns HTTP 409. A shell trap or execution deadline returns 422 and requires a service restart. The default evaluation deadline is 40 seconds. Scripts are limited to 4 KiB and captured output to 8 KiB per stream. The tool catalog restricts names and arguments per caller. Use a separate instance for each independent trust boundary.
