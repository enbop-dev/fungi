//! One HTTP/1.1 request per connection. Never accept an arbitrary DNS name,
//! a cross-origin command, a simple HTML form submission or a chunked body.
use brush_shell::LINE_LIMIT;

#[derive(Debug, Eq, PartialEq)]
pub enum Route {
    Page,
    Command(usize),
}

pub fn route(bytes: &[u8]) -> Option<Route> {
    let mut headers = [httparse::EMPTY_HEADER; 40];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(bytes).ok()? != httparse::Status::Complete(bytes.len()) || req.version != Some(1) {
        return None;
    }
    let header = |name: &str| {
        let mut matches = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let value = matches.next()?.value;
        matches.next().is_none().then_some(value)
    };
    let host = std::str::from_utf8(header("host")?).ok()?;
    let (addr, port) = host.split_once(':')?;
    if !matches!(addr, "127.0.0.1" | "localhost")
        || port.parse::<u16>().ok()? < 1024
        || !port.bytes().all(|b| b.is_ascii_digit())
        || req
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return None;
    }
    match (req.method?, req.path?) {
        ("GET", "/")
            if !req
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("content-length")) =>
        {
            Some(Route::Page)
        }
        ("POST", "/run")
            if header("origin")? == format!("http://{host}").as_bytes()
                && header("x-fungi-terminal")? == b"1"
                && header("content-type")? == b"text/plain" =>
        {
            let length = header("content-length")?;
            if !length.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let size = std::str::from_utf8(length).ok()?.parse().ok()?;
            (1..LINE_LIMIT)
                .contains(&size)
                .then_some(Route::Command(size))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const POST: &str = "POST /run HTTP/1.1\r\nHost: 127.0.0.1:18443\r\nOrigin: http://127.0.0.1:18443\r\nX-Fungi-Terminal: 1\r\nContent-Type: text/plain\r\nContent-Length: 7\r\n\r\n";

    #[test]
    fn accepts_local_page_and_same_origin_commands() {
        assert_eq!(
            route(b"GET / HTTP/1.1\r\nHost: localhost:3001\r\n\r\n"),
            Some(Route::Page)
        );
        assert_eq!(route(POST.as_bytes()), Some(Route::Command(7)));
    }

    #[test]
    fn rejects_cross_origin_and_ambiguous_requests() {
        for bad in [
            POST.replace("127.0.0.1", "example.org"),
            POST.replace("http://127.0.0.1:18443", "http://127.0.0.1:18444"),
            POST.replace("Origin", "Other"),
            POST.replace("X-Fungi-Terminal", "Other"),
            POST.replace("text/plain", "application/json"),
            POST.replace("POST", "OPTIONS"),
            POST.replace("Length: 7", "Length: 256"),
            POST.replace("Length: 7", "Length: 7\r\nContent-Length: 7"),
            POST.replace("Origin:", "Origin: null\r\norigin:"),
            POST.replace("Host:", "HOST: attacker\r\nHost:"),
            POST.replace("Host:", "Transfer-Encoding: chunked\r\nHost:"),
            format!("{POST}extra"),
        ] {
            assert_eq!(route(bad.as_bytes()), None, "{bad:?}");
        }
    }
}
