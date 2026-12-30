//! Linux CLI test using real WASI guests, a trusted client and an untrusted peer.
use super::*;
use std::{fs, path::Path};

#[track_caller]
fn wait_for(message: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {message}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn logs(home: &Path, name: &str) -> String {
    run_cli(home, ["service", "logs", name]).stdout
}

fn wait_status(home: &Path, name: &str, status: &str) {
    wait_for(status, || {
        run_cli(home, ["service", "inspect", name])
            .stdout
            .contains(status)
    });
}

fn echo(address: &str) -> TcpStream {
    let mut stream = connect_with_retry(address, Duration::from_secs(10));
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream.write_all(b"abc\n").unwrap();
    let mut data = [0; 4];
    stream.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"abc\n");
    stream
}

#[track_caller]
fn closed(mut stream: TcpStream) {
    match stream.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected closed socket, got {other:?}"),
    }
}

fn check_forward_denied(address: &str) {
    if let Ok(mut socket) = TcpStream::connect(address) {
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let _ = socket.write_all(b"abc\n");
        closed(socket);
    }
}

// The old forward must not reach an unrelated listener reusing the port.
fn check_unpublished(port: u16, address: &str) {
    let guard = TcpListener::bind(("127.0.0.1", port)).unwrap();
    guard.set_nonblocking(true).unwrap();
    check_forward_denied(address);
    assert_eq!(
        guard.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "build the WASI guests and set FUNGI_TEST_GUESTS as in crates/runtime/README.md"]
fn task_service_lifecycle() {
    let guests =
        fs::canonicalize(std::env::var_os("FUNGI_TEST_GUESTS").expect("FUNGI_TEST_GUESTS"))
            .unwrap();
    let parent = guests.join("wasm32-wasip3/release/task-echo.wasm");
    let child = guests.join("wasm32-wasip2/release/task-example-child.wasm");
    let tmp = TempDir::new().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| tmp.path().join(n));
    let swarm = reserve_port();
    init_fungi_dir(&b, 0, swarm);
    let host = start_daemon(&b);
    let peer = wait_peer_id(&b);
    let client = |node: &Path| {
        init_fungi_dir(node, 0, reserve_port());
        let daemon = start_daemon(node);
        wait_peer_id(node);
        run_cli(
            node,
            [
                "device",
                "add",
                "b",
                &peer,
                "--addr",
                &format!("/ip4/127.0.0.1/tcp/{swarm}/p2p/{peer}"),
            ],
        );
        daemon
    };
    let _trusted = client(&a);
    let _untrusted = client(&c);
    run_cli(&b, ["device", "add", "a", &wait_peer_id(&a)]);
    run_cli_with_input(&b, ["device", "trust", "a"], "y\n");

    let tools = b.join("appdata/demo");
    fs::create_dir_all(&tools).unwrap();
    fs::copy(&child, tools.join("task-example-child.wasm")).unwrap();
    std::os::unix::fs::symlink(&child, tools.join("outside.wasm")).unwrap();
    let nested = tools.join("nested.wasm");
    fs::write(
        &nested,
        wat::parse_str(include_str!("../fixtures/task-import.wat")).unwrap(),
    )
    .unwrap();
    // This command links only where task imports are available.
    run_cli(&b, ["run", "--tasks", nested.to_str().unwrap()]);

    let manifest = |name: &str, component: &Path, args: &str, tasks: bool, endpoint: &str| {
        let port = reserve_port();
        let path = b.join(format!("{name}.fungi.md"));
        fs::write(
            &path,
            format!(
                r#"---
fungi: service/v1
id: {name}
run:
  provider: wasmtime
  permissions: {{ tasks: {tasks} }}
  source: {{ file: {component:?} }}
  env: {{ PORT: "{port}", CHECK_ISOLATION: "1", CHECK_NO_PREOPENS: "1" }}
  mounts:
    - {{ from: {tools:?}, to: /demo }}
  args: [{args}]
publish:
  {endpoint}:
    tcp: {{ port: {port} }}
    client: {{ kind: raw }}
---
"#
            ),
        )
        .unwrap();
        (port, path)
    };
    let apply = |node: &Path, name: &str, path: &Path| {
        run_cli(
            node,
            ["service", "apply", name, "--yes", path.to_str().unwrap()],
        );
    };
    let denied = |node: &Path, name: &str| {
        let start = run_cli_result_with_retry(node, ["service", "start", name], "");
        assert!(
            !start.status.success() && start.stderr.contains("--task-control"),
            "{}",
            start.stderr
        );
        wait_status(&b, "echo", "stopped");
    };
    let forward = |name| extract_local_address(&run_cli(&a, [name]).stdout);
    let (port, path) = manifest("echo", &parent, "", true, "main");
    apply(&b, "echo", &path);
    denied(&b, "echo");
    denied(&a, "echo@b");

    let (ordinary, path) = manifest("plain", &child, "--listen-once", false, "main");
    apply(&b, "plain", &path);
    run_cli(&b, ["service", "start", "plain"]);
    wait_for("ordinary start", || {
        logs(&b, "plain").contains("ordinary ready")
    });
    host.stop_gracefully();

    let enabled = || {
        let host = start_daemon_with_args(&b, &["--task-control"]);
        assert_eq!(wait_peer_id(&b), peer);
        host
    };
    let mut host = enabled();
    wait_for("ordinary restore", || {
        logs(&b, "plain").matches("ordinary ready").count() >= 2
    });
    let address = forward("plain@b");
    drop(echo(&address));
    wait_status(&b, "plain", "exited(0)");
    run_cli(&b, ["service", "stop", "plain"]);
    check_unpublished(ordinary, &address);

    // Enabling the node does not grant task imports to an ordinary service,
    // even when its guest arguments look like launcher flags.
    let (_, path) = manifest("undeclared", &nested, "--tasks", false, "main");
    apply(&b, "undeclared", &path);
    run_cli(&b, ["service", "start", "undeclared"]);
    wait_status(&b, "undeclared", "exited(1)");
    assert!(logs(&b, "undeclared").contains("fungi:runtime/tasks"));
    run_cli(&b, ["service", "stop", "undeclared"]);

    let ready = |count| {
        wait_for("task echo and child isolation checks", || {
            logs(&b, "echo").matches("task echo ready").count() >= count
        });
    };
    assert!(
        !run_cli_result(&c, ["service", "start", "echo@b"], "")
            .status
            .success()
    );
    run_cli(&a, ["service", "start", "echo@b"]);
    run_cli(&b, ["service", "start", "echo"]);
    ready(1);
    let connect = ["service", "connect", "echo@b/main"];
    assert!(!run_cli_result(&c, connect, "").status.success());
    let address = forward("echo@b");
    drop(echo(&address));
    wait_for("cancel after disconnect", || {
        logs(&b, "echo").contains("task echo cancelled")
    });

    // Revocation affects new control and data streams on an existing connection.
    run_cli(&b, ["device", "untrust", "a"]);
    assert!(
        !run_cli_result(&a, ["service", "stop", "echo@b"], "")
            .status
            .success()
    );
    check_forward_denied(&address);
    assert!(!run_cli_result(&a, connect, "").status.success());
    run_cli_with_input(&b, ["device", "trust", "a"], "y\n");

    // Let the service exit normally without inspect or another control call
    // triggering cleanup. Only the echo worker should still be running.
    let worker = Command::new("ps")
        .args(["--ppid", &host.child.id().to_string(), "-o", "pid="])
        .output()
        .unwrap();
    let pid: u32 = String::from_utf8(worker.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("single echo worker");
    let worker = std::path::PathBuf::from(format!("/proc/{pid}"));
    assert!(worker.exists());
    let mut end = connect_with_retry(&address, Duration::from_secs(5));
    end.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    end.write_all(b"bye\n").unwrap();
    closed(end);
    wait_for("automatic worker reap", || !worker.exists());
    check_unpublished(port, &address);
    wait_status(&b, "echo", "exited(0)");

    run_cli(&b, ["service", "start", "echo"]);
    ready(2);
    let address = forward("echo@b");
    let active = echo(&address);
    run_cli(&a, ["service", "stop", "echo@b"]);
    closed(active);
    assert!(logs(&b, "echo").contains("WASI service task cancelled"));
    check_unpublished(port, &address);

    // A hard daemon exit must release the worker. Desired running survives,
    // but a restart without the flag must neither run nor publish the service.
    run_cli(&a, ["service", "start", "echo@b"]);
    ready(3);
    let address = forward("echo@b");
    let active = echo(&address);
    host.kill_and_wait();
    closed(active);
    let host = start_daemon(&b);
    assert_eq!(wait_peer_id(&b), peer);
    wait_status(&b, "echo", "stopped");
    denied(&b, "echo");
    denied(&a, "echo@b");
    check_unpublished(port, &address);
    host.stop_gracefully();

    let host = enabled();
    ready(4);
    let address = forward("echo@b");
    let active = echo(&address);
    // Trusted remote replacement retires the active task and its old
    // protocol. The new ordinary service must work on its own endpoint.
    let (_, path) = manifest("echo", &child, "--listen-once", false, "replacement");
    apply(&a, "echo@b", &path);
    closed(active);
    check_unpublished(port, &address);
    wait_for("ordinary replacement", || {
        logs(&b, "echo").contains("ordinary ready")
    });
    drop(echo(&forward("echo@b")));
    wait_status(&b, "echo", "exited(0)");
    run_cli(&b, ["service", "stop", "echo"]);
    host.stop_gracefully();
}
