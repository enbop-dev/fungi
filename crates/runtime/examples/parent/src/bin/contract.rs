//! Exercise the WIT boundary with a real command component.
wit_bindgen::generate!({ path: "../../wit", world: "task-host", generate_all });

use fungi::runtime::tasks::{ExitStatus, SpawnError, Spawned, spawn};
use futures_util::future::{join, join3};

const CHILD: &str = "/demo/task-example-child.wasm";

async fn arguments() {
    let Spawned {
        child,
        stdout,
        stderr,
    } = spawn(CHILD.into(), vec!["你好 world".into()], None)
        .await
        .unwrap();
    assert_eq!(
        stdout.collect().await,
        format!("{CHILD} 你好 world\n").as_bytes()
    );
    assert!(stderr.collect().await.is_empty());
    for _ in 0..2 {
        assert!(matches!(child.wait().await, ExitStatus::Exited(0)));
    }
}

async fn filesystem() {
    assert_eq!(std::env::var("PARENT_ONLY").unwrap(), "yes");
    let input = std::fs::read("/data/input.txt").unwrap();
    let (arg, expected) = if std::env::var_os("CHECK_NO_PREOPENS").is_some() {
        ("--check-no-preopens", Vec::new())
    } else {
        ("--read", input)
    };
    let task = spawn(CHILD.into(), vec![arg.into()], None).await.unwrap();
    let (out, err, status) = join3(
        task.stdout.collect(),
        task.stderr.collect(),
        task.child.wait(),
    )
    .await;
    assert!(err.is_empty(), "{:?}", String::from_utf8_lossy(&err));
    assert_eq!(out, expected);
    assert!(matches!(status, ExitStatus::Exited(0)));
}

async fn streams() {
    let (mut writer, reader) = wit_stream::new();
    let task = spawn(CHILD.into(), vec![], Some(reader)).await.unwrap();
    let payload = vec![b'x'; 160 * 1024];
    let input = payload.clone();
    let send = async move {
        assert!(writer.write_all(input).await.is_empty());
    };
    let (_, out, err) = join3(send, task.stdout.collect(), task.stderr.collect()).await;
    assert_eq!(out, payload);
    assert!(err.is_empty());
    assert!(matches!(task.child.wait().await, ExitStatus::Exited(0)));
}

async fn pipeline() {
    for cancel in [false, true] {
        let (mut writer, reader) = wit_stream::new();
        let first = spawn(CHILD.into(), vec![], Some(reader)).await.unwrap();
        let mut second = spawn(CHILD.into(), vec![], Some(first.stdout))
            .await
            .unwrap();
        let relay = async {
            if cancel {
                // Keep stdin open. Cancelling the producer must deliver EOF to the consumer.
                assert!(writer.write_all(vec![b'\n']).await.is_empty());
                assert_eq!(second.stdout.next().await, Some(b'\n'));
                first.child.cancel();
                assert!(matches!(first.child.wait().await, ExitStatus::Cancelled));
                assert!(second.stdout.collect().await.is_empty());
            } else {
                let payload: Vec<_> = (0..40 * 1024).flat_map(u32::to_le_bytes).collect();
                let input = payload.clone();
                let send = async move {
                    assert!(writer.write_all(input).await.is_empty());
                };
                let (_, out) = join(send, second.stdout.collect()).await;
                assert_eq!(out, payload);
                assert!(matches!(first.child.wait().await, ExitStatus::Exited(0)));
            }
        };
        let (_, err1, err2) = join3(relay, first.stderr.collect(), second.stderr.collect()).await;
        assert!(err1.is_empty() && err2.is_empty());
        assert!(matches!(second.child.wait().await, ExitStatus::Exited(0)));
    }
}

async fn nonzero_exit() {
    let task = spawn(CHILD.into(), vec!["--fail".into()], None)
        .await
        .unwrap();
    let (out, err, status) = join3(
        task.stdout.collect(),
        task.stderr.collect(),
        task.child.wait(),
    )
    .await;
    assert!(out.is_empty());
    assert_eq!(err, b"child error\n");
    assert!(matches!(status, ExitStatus::Exited(7)));
}

async fn trap() {
    let task = spawn(CHILD.into(), vec!["--trap".into()], None)
        .await
        .unwrap();
    let (_, _, status) = join3(
        task.stdout.collect(),
        task.stderr.collect(),
        task.child.wait(),
    )
    .await;
    assert!(matches!(status, ExitStatus::Failed));
    task.child.cancel();
    assert!(matches!(task.child.wait().await, ExitStatus::Failed));
}

async fn cancellation() {
    for cancel in [true, false] {
        let (mut writer, reader) = wit_stream::new();
        let (mut other_writer, other_reader) = wit_stream::new();
        let (first, second) = join(
            spawn(CHILD.into(), vec![], Some(reader)),
            spawn(CHILD.into(), vec![], Some(other_reader)),
        )
        .await;
        let sibling = second.unwrap();
        let Spawned {
            child,
            mut stdout,
            stderr,
        } = first.unwrap();
        // Keep stdin open so the child is still running at cancel or drop.
        assert!(writer.write_all(b"go\n".to_vec()).await.is_empty());
        for byte in b"go\n" {
            assert_eq!(stdout.next().await, Some(*byte));
        }
        if cancel {
            child.cancel();
            child.cancel();
            assert!(matches!(child.wait().await, ExitStatus::Cancelled));
            assert!(matches!(child.wait().await, ExitStatus::Cancelled));
        }
        drop(child);
        assert!(stdout.collect().await.is_empty());
        assert!(stderr.collect().await.is_empty());
        drop(writer);

        // Cancelling one instance must leave its sibling and streams usable.
        assert!(
            other_writer
                .write_all(b"still alive".to_vec())
                .await
                .is_empty()
        );
        drop(other_writer);
        assert_eq!(sibling.stdout.collect().await, b"still alive");
        assert!(sibling.stderr.collect().await.is_empty());
        assert!(matches!(sibling.child.wait().await, ExitStatus::Exited(0)));
    }
}

async fn paths() {
    for (path, expected) in [
        ("child.wasm", SpawnError::InvalidPath),
        ("/demo/../child.wasm", SpawnError::InvalidPath),
        ("/demo//child.wasm", SpawnError::InvalidPath),
        ("/demo-other/child.wasm", SpawnError::PermissionDenied),
        ("/demo/missing.wasm", SpawnError::NotFound),
        ("/data/input.txt", SpawnError::InvalidExecutable),
    ] {
        assert_eq!(spawn(path.into(), vec![], None).await.err(), Some(expected));
    }
}

fn main() {
    wit_bindgen::block_on(async {
        paths().await;
        join(arguments(), filesystem()).await;
        filesystem().await;
        streams().await;
        pipeline().await;
        nonzero_exit().await;
        trap().await;
        cancellation().await;
        println!("task contract passed");
    });
}
