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

use brush_shell::{LINE_LIMIT, Plan, RESULT, plan};
use clock::wasi::clocks::monotonic_clock::wait_for;
use fungi::runtime::tasks::{ExitStatus, spawn};
use futures_util::future::{Either, select, try_join, try_join_all, try_join3};
use std::{
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    net::{TcpListener, TcpStream},
    pin::pin,
    time::{Duration, Instant},
};
use wit_bindgen::{StreamReader, StreamResult};

// Keep synthetic input within a single task stream chunk so a short
// consumer (head) need not drain a large producer after its last line.
const LIMIT: usize = 4096;
type Reply<T> = Result<T, String>;

fn read_input(path: &str) -> Reply<Vec<u8>> {
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        return Err("input".into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| "input")?;
    if bytes.len() > LIMIT {
        return Err("limit".into());
    }
    Ok(bytes)
}

async fn drain(mut stream: StreamReader<u8>) -> Reply<Vec<u8>> {
    let mut bytes = Vec::with_capacity(LIMIT + 1);
    loop {
        let result;
        (result, bytes) = stream.read(bytes).await;
        if bytes.len() > LIMIT {
            return Err("limit".into());
        }
        match result {
            StreamResult::Complete(_) => continue,
            StreamResult::Dropped => return Ok(bytes),
            StreamResult::Cancelled => return Err("io".into()),
        }
    }
}

async fn watch(mut socket: Option<&TcpStream>) -> String {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if let Some(socket) = &mut socket {
            match socket.read(&mut [0]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Ok(0) | Err(_) => return "closed".into(),
                Ok(_) => return "denied".into(),
            }
        }
        wait_for(100_000_000).await;
    }
    "timeout".into()
}

async fn execute(socket: Option<&TcpStream>, plan: Plan) -> Reply<Vec<u8>> {
    let input = plan.input.map(read_input).transpose()?.unwrap_or_default();
    let (mut writer, mut reader) = wit_stream::new();
    let mut checks = Vec::new();
    let mut early_eof = false;
    for args in plan.stages {
        early_eof |= args[0] == "head";
        // Transfer the previous stdout stream directly, without buffering each stage.
        let task = spawn("/tools/coreutils.wasm".into(), args, Some(reader))
            .await
            .map_err(|_| "spawn")?;
        reader = task.stdout;
        checks.push(async move {
            let (status, stderr) =
                try_join(async { Ok(task.child.wait().await) }, drain(task.stderr)).await?;
            match status {
                ExitStatus::Exited(0) if stderr.is_empty() => Ok(()),
                ExitStatus::Exited(0) | ExitStatus::Failed | ExitStatus::Cancelled => {
                    Err("child".to_owned())
                }
                ExitStatus::Exited(code) => Err(format!("exit {code}")),
            }
        });
    }
    let send = async move {
        if !writer.write_all(input).await.is_empty() && !early_eof {
            return Err("io".to_owned());
        }
        Ok(())
    };
    let pipeline = try_join3(send, drain(reader), try_join_all(checks));
    // Dropping the unfinished pipeline also drops all outstanding task handles.
    let mut bytes = match select(pin!(watch(socket)), pin!(pipeline)).await {
        Either::Left((reason, _)) => return Err(reason),
        Either::Right((result, _)) => result?.1,
    };
    if plan.save {
        File::create_new(RESULT)
            .and_then(|mut f| f.write_all(&bytes))
            .map_err(|_| "output")?;
        bytes.clear();
    }
    Ok(bytes)
}

fn request(line: &[u8], socket: Option<&TcpStream>) -> Reply<Vec<u8>> {
    let line = line.strip_suffix(b"\n").ok_or("limit")?;
    let plan = plan(std::str::from_utf8(line).map_err(|_| "denied")?).ok_or("denied")?;
    wit_bindgen::block_on(execute(socket, plan))
}

fn receive(socket: &mut TcpStream) -> Reply<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut bytes = [0; LINE_LIMIT];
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
            return Err("closed".into());
        }
        used += count;
        if bytes[..used].contains(&b'\n') {
            socket.set_nonblocking(true).map_err(|_| "io")?;
            return request(&bytes[..used], Some(socket));
        }
    }
    Err("limit".into())
}

fn serve(mut socket: TcpStream) -> io::Result<()> {
    let result = receive(&mut socket);
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    match result {
        Ok(bytes) => {
            writeln!(socket, "OK {}", bytes.len())?;
            socket.write_all(&bytes)
        }
        Err(error) if error == "closed" => Ok(()),
        Err(error) => writeln!(socket, "ERR {error}"),
    }
}

pub fn run() -> io::Result<()> {
    if let Some(port) = std::env::var_os("PORT") {
        let port = port
            .to_string_lossy()
            .parse::<std::num::NonZeroU16>()
            .map_err(io::Error::other)?;
        let listener = TcpListener::bind(("127.0.0.1", port.get()))?;
        for incoming in listener.incoming() {
            if serve(incoming?).is_err() {
                eprintln!("connection failed");
            }
        }
    } else {
        let mut line = Vec::new();
        io::stdin()
            .lock()
            .take(LINE_LIMIT as u64)
            .read_until(b'\n', &mut line)?;
        let bytes = request(&line, None).map_err(io::Error::other)?;
        io::stdout().write_all(&bytes)?;
    }
    Ok(())
}
