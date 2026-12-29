//! Loopback test service. Only the fixed echo command is reachable.
wit_bindgen::generate!({ path: "../../wit", world: "task-host", generate_all });

use fungi::runtime::tasks::{ExitStatus, SpawnError, spawn};
use std::{
    io::{Read, Write},
    net::TcpListener,
};

fn main() -> std::io::Result<()> {
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let check = std::env::var_os("CHECK_ISOLATION").is_some();
    if check {
        // The parent can still access the fixture in either child mode.
        std::fs::File::open("/demo/nested.wasm")?;
        std::fs::OpenOptions::new()
            .write(true)
            .open("/demo/nested.wasm")?;
        wit_bindgen::block_on(async {
            let mut args = vec!["--check-isolation".into(), format!("127.0.0.1:{port}")];
            if std::env::var_os("CHECK_NO_PREOPENS").is_some() {
                args.push("--no-preopens".into());
                assert_eq!(
                    spawn("/demo/outside.wasm".into(), vec![], None).await.err(),
                    Some(SpawnError::PermissionDenied)
                );
            }
            // Check both the first load and a warm spawn.
            for _ in 0..2 {
                let probe = spawn("/demo/task-example-child.wasm".into(), args.clone(), None)
                    .await
                    .unwrap();
                assert!(matches!(probe.child.wait().await, ExitStatus::Exited(0)));
            }
            assert_eq!(
                spawn("/demo/nested.wasm".into(), vec![], None).await.err(),
                Some(SpawnError::InvalidExecutable)
            );
        });
    }
    println!("task echo ready");
    for incoming in listener.incoming() {
        let mut socket = incoming?;
        let mut frame = [0; 4];
        if socket.read_exact(&mut frame).is_err() || frame[3] != b'\n' {
            continue;
        }
        if check && &frame == b"bye\n" {
            break;
        }
        wit_bindgen::block_on(async {
            let (mut input, reader) = wit_stream::new();
            let mut task = spawn("/demo/task-example-child.wasm".into(), vec![], Some(reader))
                .await
                .unwrap();
            loop {
                assert!(input.write_all(frame.to_vec()).await.is_empty());
                for byte in &mut frame {
                    *byte = task.stdout.next().await.unwrap();
                }
                if socket.write_all(&frame).is_err()
                    || socket.read_exact(&mut frame).is_err()
                    || frame[3] != b'\n'
                {
                    break;
                }
            }
            task.child.cancel();
            assert!(matches!(task.child.wait().await, ExitStatus::Cancelled));
            println!("task echo cancelled");
        });
    }
    Ok(())
}
