//! One allowlisted tool request per loopback connection. See examples/README.md.
wit_bindgen::generate!({ path: "../../wit", world: "task-host", generate_all });

mod clock {
    // The asynchronous subset of the same WASI clock used by std::time.
    wit_bindgen::generate!({
        inline: "package wasi:clocks@0.3.0;
            interface types { type duration = u64; }
            interface monotonic-clock {
                use types.{duration};
                wait-for: async func(how-long: duration);
            }
            world timer { import monotonic-clock; }",
        generate_all
    });
}

use clock::wasi::clocks::monotonic_clock::wait_for;
use fungi::runtime::tasks::{ExitStatus, spawn};
use futures_util::future::{Either, select, try_join3};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    pin::pin,
    time::{Duration, Instant},
};
use wit_bindgen::{StreamReader, StreamResult};

const INPUT: &str = "/data/input.txt";
const LIMIT: usize = 64 * 1024;
type Reply<T> = Result<T, &'static str>;

fn parse(line: &str) -> Reply<Vec<String>> {
    match line {
        "cat input.txt" => Ok(vec!["cat".into()]),
        "head input.txt" => Ok(vec!["head".into()]),
        "wc input.txt" => Ok(vec!["wc".into(), "-c".into()]),
        _ => {
            let text = line.strip_prefix("echo ").ok_or("denied")?;
            if !text.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" .,_-".contains(&b))
            {
                return Err("denied");
            }
            Ok(vec!["echo".into(), text.into()])
        }
    }
}

fn read_input() -> Reply<Vec<u8>> {
    if !fs::symlink_metadata(INPUT).is_ok_and(|meta| meta.is_file()) {
        return Err("input");
    }
    let mut bytes = Vec::new();
    File::open(INPUT)
        .and_then(|file| file.take(LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| "input")?;
    if bytes.len() > LIMIT {
        return Err("limit");
    }
    Ok(bytes)
}

async fn drain(mut stream: StreamReader<u8>) -> Reply<Vec<u8>> {
    let mut bytes = Vec::with_capacity(LIMIT + 1);
    loop {
        let result;
        (result, bytes) = stream.read(bytes).await;
        if bytes.len() > LIMIT {
            return Err("limit");
        }
        match result {
            StreamResult::Complete(_) => continue,
            StreamResult::Dropped => return Ok(bytes),
            StreamResult::Cancelled => return Err("io"),
        }
    }
}

async fn watch(mut socket: &TcpStream) -> &'static str {
    // Clients keep their write side open. EOF, an extra request or a reset
    // drops the task handle instead of leaving the command running.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        match socket.read(&mut [0]) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Ok(0) | Err(_) => return "closed",
            Ok(_) => return "denied",
        }
        wait_for(100_000_000).await;
    }
    "timeout"
}

async fn run(socket: &TcpStream, args: Vec<String>) -> Reply<Vec<u8>> {
    let input = if args[0] == "echo" {
        Vec::new()
    } else {
        read_input()?
    };
    let head = args[0] == "head";
    let (mut writer, reader) = wit_stream::new();
    let task = spawn("/tools/coreutils.wasm".into(), args, Some(reader))
        .await
        .map_err(|_| "spawn")?;
    let send = async move {
        // head may close its input before the end of the file.
        if !writer.write_all(input).await.is_empty() && !head {
            return Err("io");
        }
        Ok(())
    };
    let execute = async {
        let (_, stdout, stderr) = try_join3(send, drain(task.stdout), drain(task.stderr)).await?;
        match task.child.wait().await {
            ExitStatus::Exited(0) if stderr.is_empty() => Ok(stdout),
            _ => Err("child"),
        }
    };
    match select(pin!(watch(socket)), pin!(execute)).await {
        Either::Left((reason, _)) => Err(reason),
        Either::Right((result, _)) => result,
    }
}

fn request(socket: &mut TcpStream) -> Reply<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut bytes = [0; 512];
    let mut used = 0;
    while used < bytes.len() {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or("timeout")?;
        socket.set_read_timeout(Some(timeout)).map_err(|_| "io")?;
        let count = socket
            .read(&mut bytes[used..])
            .map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timeout",
                _ => "io",
            })?;
        if count == 0 {
            return Err("closed");
        }
        used += count;
        if bytes[..used].contains(&b'\n') {
            let line = bytes[..used].strip_suffix(b"\n").ok_or("denied")?;
            let args = parse(std::str::from_utf8(line).map_err(|_| "denied")?)?;
            socket.set_nonblocking(true).map_err(|_| "io")?;
            return wit_bindgen::block_on(run(socket, args));
        }
    }
    Err("limit")
}

fn serve(mut socket: TcpStream) -> io::Result<()> {
    let result = request(&mut socket);
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    match result {
        Ok(bytes) => {
            writeln!(socket, "OK {}", bytes.len())?;
            socket.write_all(&bytes)
        }
        Err("closed") => Ok(()),
        Err(error) => writeln!(socket, "ERR {error}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port = std::env::var("PORT")?.parse::<std::num::NonZeroU16>()?;
    let listener = TcpListener::bind(("127.0.0.1", port.get()))?;
    for incoming in listener.incoming() {
        if let Err(error) = serve(incoming?) {
            eprintln!("tool connection failed: {error}");
        }
    }
    Ok(())
}
