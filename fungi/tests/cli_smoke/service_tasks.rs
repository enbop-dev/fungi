//! Exercise the Linux daemon entry point, real WASI guests and two peer trust levels.
use super::*;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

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

// The old local forward must not reach an unrelated listener reusing the port.
fn check_unpublished(port: u16, forward: &str) {
    let guard = TcpListener::bind(("127.0.0.1", port)).unwrap();
    guard.set_nonblocking(true).unwrap();
    if let Ok(mut socket) = TcpStream::connect(forward) {
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = socket.write_all(b"abc\n");
        closed(socket);
    }
    assert_eq!(
        guard.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "build both WASI examples and set FUNGI_TEST_GUESTS as in crates/runtime/README.md"]
fn one_shot_service_lifecycle() {
    let guests =
        fs::canonicalize(std::env::var_os("FUNGI_TEST_GUESTS").expect("FUNGI_TEST_GUESTS"))
            .unwrap();
    let parent = guests.join("wasm32-wasip3/release/task-echo.wasm");
    let child = guests.join("wasm32-wasip2/release/task-example-child.wasm");
    let tmp = TempDir::new().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| tmp.path().join(n));
    let swarm = reserve_port();
    init_fungi_dir(&b, 0, swarm);
    let setup = start_daemon(&b);
    let peer = wait_peer_id(&b);
    let tools = b.join("appdata/demo");
    fs::create_dir_all(&tools).unwrap();
    fs::copy(&child, tools.join("task-example-child.wasm")).unwrap();
    let nested = tools.join("nested.wasm");
    fs::write(
        &nested,
        wat::parse_str(include_str!("../fixtures/task-import.wat")).unwrap(),
    )
    .unwrap();
    for rejected in [
        run_cli_result(
            &b,
            ["run", "--no-task-preopens", nested.to_str().unwrap()],
            "",
        ),
        run_cli_result(&b, ["daemon", "--no-task-preopens"], ""),
    ] {
        assert!(!rejected.status.success() && rejected.stderr.contains("required"));
    }
    std::os::unix::fs::symlink(&child, tools.join("outside.wasm")).unwrap();
    // The same P2 command requires the task resource and links on a task host.
    run_cli(&b, ["run", "--tasks", nested.to_str().unwrap()]);

    let install = |name: &str, component: &Path, args: &str, tasks: bool| {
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
  source: {{ file: {:?} }}
  env: {{ PORT: "{port}", CHECK_ISOLATION: "1" }}
  mounts:
    - {{ from: {tools:?}, to: /demo }}
  args: [{args}]
publish:
  main:
    tcp: {{ port: {port} }}
    client: {{ kind: raw }}
---
"#,
                component
            ),
        )
        .unwrap();
        run_cli(
            &b,
            ["service", "apply", name, "--yes", path.to_str().unwrap()],
        );
        (port, path)
    };
    let (port, path) = install("echo", &parent, "--tasks", true);
    let saved = fs::read_dir(b.join("services"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|dir| dir.join("service.yaml").is_file())
        .unwrap();
    let id = saved.file_name().unwrap().to_str().unwrap();
    let hash = |file: &Path| format!("{:x}", Sha256::digest(fs::read(file).unwrap()));
    let grant = format!(
        "{id}:{}:{}",
        hash(&saved.join("service.yaml")),
        hash(&parent)
    );
    let stopped = || {
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(saved.join("state.json")).unwrap()).unwrap();
        assert_eq!(state["desired_state"], "stopped");
    };
    let denied = |node: &Path, name: &str| {
        let start = run_cli_result(node, ["service", "start", name], "");
        assert!(
            !start.status.success() && start.stderr.contains("local authorization"),
            "{}",
            start.stderr
        );
        wait_status(&b, "echo", "stopped");
        stopped();
    };
    denied(&b, "echo");
    let (ordinary, _) = install("plain", &child, "--listen-once", false);
    run_cli(&b, ["service", "start", "plain"]);
    wait_for("ordinary start", || {
        logs(&b, "plain").contains("ordinary ready")
    });
    setup.stop_gracefully();

    let launch = |grant: &str, restricted: bool| {
        let previous = fs::read_to_string(b.join("runtime/wasmtime/echo/runtime.log"))
            .unwrap_or_default()
            .matches("task echo ready")
            .count();
        let mut args = vec!["--start-with-tasks", grant];
        if restricted {
            args.push("--no-task-preopens");
        }
        let daemon = start_daemon_with_args(&b, &args);
        wait_peer_id(&b);
        wait_for("task host and child isolation probes", || {
            logs(&b, "echo").matches("task echo ready").count() > previous
        });
        stopped();
        daemon
    };
    let host = launch(&grant, false);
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
    assert!(!run_cli_result(&c, ["echo@b"], "").status.success());
    assert!(
        !run_cli_result(&c, ["service", "start", "echo@b"], "")
            .status
            .success()
    );
    run_cli(&a, ["service", "start", "echo@b"]);
    run_cli(&b, ["service", "start", "echo"]);
    stopped();

    let forward = |name| extract_local_address(&run_cli(&a, [name]).stdout);
    wait_for("ordinary restore", || {
        logs(&b, "plain").matches("ordinary ready").count() >= 2
    });
    let plain_address = forward("plain@b");
    drop(echo(&plain_address));
    wait_status(&b, "plain", "exited(0)");
    run_cli(&b, ["service", "stop", "plain"]);
    check_unpublished(ordinary, &plain_address);

    let address = forward("echo@b");
    drop(echo(&address));
    wait_for("child cancellation", || {
        logs(&b, "echo").contains("task echo cancelled")
    });
    // No inspect or service-control call may be needed to reap a natural exit.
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
    stopped();
    host.stop_gracefully();

    // Stopping locally while the P3 service owns a live P2 child must join
    // the root task in the worker, not just kill the process.
    let host = launch(&grant, false);
    let address = forward("echo@b");
    let active = echo(&address);
    assert!(!logs(&b, "echo").contains("WASI service task cancelled"));
    run_cli(&b, ["service", "stop", "echo"]);
    closed(active);
    assert!(logs(&b, "echo").contains("WASI service task cancelled"));
    check_unpublished(port, &address);
    denied(&b, "echo");
    denied(&a, "echo@b");
    host.stop_gracefully();

    let host = launch(&grant, false);
    let address = forward("echo@b");
    let active = echo(&address);
    run_cli(&a, ["service", "stop", "echo@b"]);
    closed(active);
    check_unpublished(port, &address);
    denied(&a, "echo@b");
    host.stop_gracefully();

    let mut host = launch(&grant, false);
    let address = forward("echo@b");
    let active = echo(&address);
    host.kill_and_wait();
    closed(active);
    let plain = start_daemon(&b);
    wait_peer_id(&b);
    stopped();
    wait_status(&b, "echo", "stopped");
    check_unpublished(port, &address);
    plain.stop_gracefully();

    let host = launch(&grant, false);
    let address = forward("echo@b");
    let active = echo(&address);
    let replacement = fs::read_to_string(&path)
        .unwrap()
        .replace("[--tasks]", "[--tasks, --start-with-tasks, fake]");
    fs::write(&path, &replacement).unwrap();
    run_cli(
        &a,
        [
            "service",
            "apply",
            "echo@b",
            "--yes",
            path.to_str().unwrap(),
        ],
    );
    closed(active);
    stopped();
    check_unpublished(port, &address);
    denied(&a, "echo@b");
    host.stop_gracefully();
    let reject = |grant: &str, message: &str| {
        let result = run_cli_result(
            &b,
            [
                "daemon",
                "--exit-on-stdin-close",
                "--start-with-tasks",
                grant,
            ],
            "",
        );
        assert!(
            !result.status.success() && result.stderr.contains(message),
            "{}",
            result.stderr
        );
        stopped();
    };
    reject(&grant, "reviewed manifest");

    // The owner can deny all child preopens without denying the parent's
    // access to its command. The guest checks cold and warm child launches.
    let restricted = replacement.replace(
        r#"CHECK_ISOLATION: "1""#,
        r#"CHECK_ISOLATION: "1", CHECK_NO_PREOPENS: "1""#,
    );
    fs::write(&path, restricted).unwrap();
    let host = start_daemon(&b);
    wait_peer_id(&b);
    run_cli(
        &b,
        ["service", "apply", "echo", "--yes", path.to_str().unwrap()],
    );
    host.stop_gracefully();

    let saved_hash = hash(&saved.join("service.yaml"));
    let staged = b.join("artifacts/services").join(id).join("component.wasm");
    let current = format!("{id}:{saved_hash}:{}", hash(&staged));
    let host = launch(&current, true);
    run_cli(&a, ["service", "start", "echo@b"]);
    stopped();
    let address = forward("echo@b");
    let active = echo(&address);
    run_cli(&b, ["service", "stop", "echo"]);
    closed(active);
    check_unpublished(port, &address);
    denied(&a, "echo@b");
    host.stop_gracefully();

    // Only a daemon explicitly listening for owner commands can accept an
    // online approval. Keep the node alive across revocation and reapproval.
    let status = ["daemon", "tasks", "status"];
    let approve = ["daemon", "tasks", "grant", &current];
    let revoke = ["daemon", "tasks", "revoke"];
    assert!(!run_cli_result(&a, status, "").status.success());
    let host = start_daemon_with_args(&b, &["--task-control"]);
    assert_eq!(wait_peer_id(&b), peer);
    let inactive = || assert_eq!(run_cli(&b, status).stdout.trim(), "inactive");
    inactive();
    assert!(
        !run_cli_result(&b, ["daemon", "tasks", "grant", &grant], "")
            .status
            .success()
    );
    denied(&a, "echo@b");
    let active = format!(r#"active service="echo" id="{id}" child-preopens=none"#);
    for _ in 0..2 {
        let before = logs(&b, "echo").matches("task echo ready").count();
        assert_eq!(run_cli(&b, approve).stdout.trim(), active);
        assert_eq!(run_cli(&b, status).stdout.trim(), active);
        assert!(!run_cli_result(&b, approve, "").status.success());
        wait_for("online launch with isolated children", || {
            logs(&b, "echo").matches("task echo ready").count() > before
        });
        run_cli(&a, ["service", "start", "echo@b"]);
        stopped();
        let address = forward("echo@b");
        let stream = echo(&address);
        assert_eq!(run_cli(&b, revoke).stdout.trim(), "inactive");
        closed(stream);
        check_unpublished(port, &address);
        inactive();
        denied(&a, "echo@b");
        denied(&b, "echo");
    }
    run_cli(&b, approve);
    host.stop_gracefully();
    let host = start_daemon_with_args(&b, &["--task-control"]);
    assert_eq!(wait_peer_id(&b), peer);
    inactive();
    denied(&b, "echo");
    fs::copy(&child, &staged).unwrap();
    assert!(!run_cli_result(&b, approve, "").status.success());
    inactive();
    host.stop_gracefully();
    reject(&current, "staged component");

    // Matching hashes alone cannot enable tasks on an undeclared service.
    let host = start_daemon(&b);
    wait_peer_id(&b);
    let no_request = fs::read_to_string(&path)
        .unwrap()
        .replace("tasks: true", "tasks: false");
    fs::write(&path, no_request).unwrap();
    run_cli(
        &b,
        ["service", "apply", "echo", "--yes", path.to_str().unwrap()],
    );
    host.stop_gracefully();
    let current = format!(
        "{id}:{}:{}",
        hash(&saved.join("service.yaml")),
        hash(&staged)
    );
    reject(&current, "must request run.permissions.tasks");
}
