use brush_terminal::{Route, route};
use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

const PAGE: &[u8] = include_bytes!("../generated/index.html");
const SCRIPT_HASH: &str = include_str!("../generated/script.sha256");

fn reply(socket: &mut TcpStream, status: &str, mime: &str, body: &[u8]) -> io::Result<()> {
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: {mime}; charset=utf-8\r\nContent-Length: {}\r\n\
        Cache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\
        Cross-Origin-Resource-Policy: same-origin\r\nCross-Origin-Opener-Policy: same-origin\r\n\
        Referrer-Policy: same-origin\r\nContent-Security-Policy: default-src 'none'; \
        script-src 'sha256-{SCRIPT_HASH}'; style-src 'unsafe-inline'; connect-src 'self'; \
        frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\r\n",
        body.len()
    )?;
    socket.write_all(body)
}

fn handle(mut socket: TcpStream) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut bytes = [0; 8192];
    let mut used = 0;
    while used < bytes.len() {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        socket.set_read_timeout(Some(timeout))?;
        let n = socket.read(&mut bytes[used..])?;
        if n == 0 {
            return Ok(());
        }
        used += n;
        let Some(end) = bytes[..used]
            .windows(4)
            .position(|s| s == b"\r\n\r\n")
            .map(|p| p + 4)
        else {
            continue;
        };
        match route(&bytes[..end]) {
            Some(Route::Page) if used == end => {
                return reply(&mut socket, "200 OK", "text/html", PAGE);
            }
            Some(Route::Command(len)) if used < end + len => continue,
            Some(Route::Command(len)) if used == end + len => {
                let mut line = bytes[end..used].to_vec();
                line.push(b'\n');
                socket.set_nonblocking(true)?;
                return match brush_shell::guest::request(&line, Some(&socket)) {
                    Ok(out) => reply(&mut socket, "200 OK", "text/plain", &out),
                    Err(e) if e == "closed" => Ok(()),
                    Err(e) => reply(
                        &mut socket,
                        "422 Unprocessable Content",
                        "text/plain",
                        e.as_bytes(),
                    ),
                };
            }
            _ => break,
        }
    }
    reply(&mut socket, "403 Forbidden", "text/plain", b"forbidden")
}

pub fn run() -> io::Result<()> {
    let port = std::env::var("PORT")
        .map_err(io::Error::other)?
        .parse::<std::num::NonZeroU16>()
        .map_err(io::Error::other)?;
    let listener = TcpListener::bind(("127.0.0.1", port.get()))?;
    for incoming in listener.incoming() {
        // Browsers can abandon speculative connections before sending headers.
        let _ = handle(incoming?);
    }
    Ok(())
}
