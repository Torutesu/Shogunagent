//! A tiny **loopback-only** HTTP/1.1 client for talking to the local daemon (`127.0.0.1:<port>`).
//!
//! It is a raw `TcpStream` on purpose: the FR-TR-03 egress guard forbids any HTTP-client crate
//! outside shogun-core, and this is not an external egress — it's loopback IPC to the user's own
//! daemon. Hand-rolling a `Connection: close` request keeps the CLI dependency-free and the guard
//! green. Response parsing ([`parse_response`]) is pure and unit-tested.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// A parsed HTTP response: status code + body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// Send one request to `127.0.0.1:<port>` and read the whole response (`Connection: close`).
pub fn request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> std::io::Result<HttpResponse> {
    request_with(port, method, path, token, body, &[])
}

/// [`request`] with extra headers (the MCP transport names the method and tool in them).
pub fn request_with(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> std::io::Result<HttpResponse> {
    request_within(port, method, path, token, body, headers, read_timeout_for(path))
}

/// [`request_with`], waiting at most `limit` for the server to take the request and to answer.
#[allow(clippy::too_many_arguments)]
pub fn request_within(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
    headers: &[(&str, &str)],
    limit: Duration,
) -> std::io::Result<HttpResponse> {
    // A value with a line break would add a header of its own.
    if headers.iter().any(|(_, value)| value.contains(['\r', '\n'])) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let extra: String = headers.iter().map(|(name, value)| format!("{name}: {value}\r\n")).collect();
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit.min(Duration::from_secs(10))))?;

    let body = body.unwrap_or("");
    let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    Ok(parse_response(&String::from_utf8_lossy(&raw)))
}

/// How long to wait for the answer. Ten seconds for everything but a translate / reply-draft
/// request (issue #279), which the server holds open while the app runs it on the user's model
/// and answers within about 45 seconds (then with a job id to poll), and an AI search (issue
/// #940), which the server holds for up to about 30 seconds before answering with keyword results.
pub fn read_timeout_for(path: &str) -> Duration {
    if path == "/v1/translate" || path == "/v1/translate/reply_draft" {
        Duration::from_secs(75)
    } else if path.starts_with("/v1/memory/search?") && path.split(['?', '&']).any(|kv| kv == "mode=ai") {
        // #940 B2b: the server waits for the app's AI step (up to ~30 s) before falling back.
        Duration::from_secs(45)
    } else if path == "/mcp" {
        // One route for every tool: as long as the slowest of them.
        Duration::from_secs(75)
    } else {
        Duration::from_secs(10)
    }
}

/// Parse a raw HTTP/1.1 response into status + body. Pure.
pub fn parse_response(raw: &str) -> HttpResponse {
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    // Body is everything after the header/body separator; a streamed answer (the audit export)
    // arrives chunked and is reassembled.
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    let chunked = head
        .lines()
        .any(|line| line.to_ascii_lowercase().replace(' ', "") == "transfer-encoding:chunked");
    let body = if chunked { dechunk(body) } else { body.to_string() };
    HttpResponse { status, body }
}

/// Reassemble an HTTP/1.1 chunked body. A malformed or cut-short stream keeps what was complete.
fn dechunk(mut rest: &str) -> String {
    let mut out = String::new();
    while let Some((size_line, after)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16) else {
            break;
        };
        if size == 0 || after.len() < size || !after.is_char_boundary(size) {
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_translate_requests_wait_longer_than_ten_seconds() {
        assert_eq!(read_timeout_for("/v1/translate"), Duration::from_secs(75));
        assert_eq!(read_timeout_for("/v1/translate/reply_draft"), Duration::from_secs(75));
        assert_eq!(read_timeout_for("/v1/translate/jobs/3"), Duration::from_secs(10));
        assert_eq!(read_timeout_for("/v1/translate/pair"), Duration::from_secs(10));
        assert_eq!(read_timeout_for("/v1/memory/search"), Duration::from_secs(10));
        assert_eq!(read_timeout_for("/v1/memory/search?q=launch"), Duration::from_secs(10));
        assert_eq!(read_timeout_for("/v1/memory/search?q=launch&mode=ai"), Duration::from_secs(45));
        assert_eq!(read_timeout_for("/v1/memory/search?q=mode%3Dai"), Duration::from_secs(10));
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn parse_response_extracts_status_and_body() {
        let raw = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        let r = parse_response(raw);
        assert_eq!(r.status, 200);
        assert_eq!(r.body, "{\"ok\":true}");
    }

    #[test]
    fn a_chunked_body_is_reassembled() {
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n7\r\n, world\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).body, "hello, world");
        // Cut short: only the complete chunks.
        let cut = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n7\r\n, wo";
        assert_eq!(parse_response(cut).body, "hello");
    }

    #[test]
    fn parse_response_handles_401_and_empty_body() {
        let r = parse_response("HTTP/1.1 401 Unauthorized\r\n\r\n");
        assert_eq!(r.status, 401);
        assert_eq!(r.body, "");
        // a malformed line → status 0
        assert_eq!(parse_response("garbage").status, 0);
    }

    #[test]
    fn request_speaks_to_a_loopback_server_and_sends_headers() {
        // a one-shot mock server on an ephemeral port
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).unwrap();
            let received = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\n\r\n{\"id\":9}")
                .unwrap();
            received
        });

        let resp = request(port, "POST", "/v1/memory/notes", Some("tok"), Some("hello")).unwrap();
        assert_eq!(resp.status, 202);
        assert_eq!(resp.body, "{\"id\":9}");

        let received = handle.join().unwrap();
        assert!(received.starts_with("POST /v1/memory/notes HTTP/1.1"));
        assert!(received.contains("Authorization: Bearer tok"));
        assert!(received.contains("Content-Length: 5"));
        assert!(received.ends_with("hello"));
    }
}
