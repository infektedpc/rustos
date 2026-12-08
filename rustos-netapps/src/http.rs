//! Minimal HTTP/1.1 client (RFC 9112) — no TLS, no proxies.
//!
//! Request: `GET /path HTTP/1.1\r\nHost: ...\r\nConnection: close\r\n\r\n`
//! Response parsing handles: status line, headers (case-insensitive
//! lookup), `Content-Length` bodies, and `Transfer-Encoding: chunked`
//! bodies. The client reads until the body is complete or the
//! connection closes, so it works over the mock TCP transport in
//! tests as well as over a real `rustos-net` TCP stream.

use crate::transport::{Ipv4, TcpTransport};

/// A parsed HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Build a minimal GET request.
pub fn build_get_request(host: &str, path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: rustos-netapps/0.1\r\nConnection: close\r\nAccept: */*\r\n\r\n")
}

/// Errors from response parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Truncated,
    BadStatusLine,
    BadStatusCode,
    BadChunkSize,
    BadHeader,
}

/// Parse one full HTTP response from `data` (headers + complete body).
/// Returns the response and the number of bytes consumed.
pub fn parse_response(data: &[u8]) -> Result<(HttpResponse, usize), HttpError> {
    let text = core::str::from_utf8(data).map_err(|_| HttpError::BadStatusLine)?;
    let header_end = text.find("\r\n\r\n").ok_or(HttpError::Truncated)?;
    let head = &text[..header_end];
    let mut lines = head.lines();
    let status_line = lines.next().ok_or(HttpError::BadStatusLine)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().ok_or(HttpError::BadStatusLine)?;
    if !version.starts_with("HTTP/") {
        return Err(HttpError::BadStatusLine);
    }
    let status: u16 = parts
        .next()
        .ok_or(HttpError::BadStatusCode)?
        .parse()
        .map_err(|_| HttpError::BadStatusCode)?;
    let reason = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        let (k, v) = line.split_once(':').ok_or(HttpError::BadHeader)?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let body_start = header_end + 4;
    let mut resp = HttpResponse {
        status,
        reason,
        headers,
        body: Vec::new(),
    };
    let is_chunked = resp
        .header("Transfer-Encoding")
        .map(|v| v.eq_ignore_ascii_case("chunked"))
        .unwrap_or(false);
    if is_chunked {
        let (body, consumed) = decode_chunked(&data[body_start..])?;
        resp.body = body;
        Ok((resp, body_start + consumed))
    } else if let Some(len) = resp.header("Content-Length").and_then(|v| v.parse::<usize>().ok()) {
        if data.len() < body_start + len {
            return Err(HttpError::Truncated);
        }
        resp.body = data[body_start..body_start + len].to_vec();
        Ok((resp, body_start + len))
    } else {
        // No length: body is everything up to connection close.
        resp.body = data[body_start..].to_vec();
        Ok((resp, data.len()))
    }
}

/// Decode a chunked body. Returns (body, bytes consumed).
pub fn decode_chunked(data: &[u8]) -> Result<(Vec<u8>, usize), HttpError> {
    let mut body = Vec::new();
    let mut pos = 0usize;
    loop {
        // Chunk-size line, terminated by CRLF (may carry extensions after ';').
        let line_end = find_crlf(data, pos).ok_or(HttpError::Truncated)?;
        let line = core::str::from_utf8(&data[pos..line_end]).map_err(|_| HttpError::BadChunkSize)?;
        let size_str = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| HttpError::BadChunkSize)?;
        pos = line_end + 2;
        if size == 0 {
            // Final chunk: consume the trailing CRLF after it.
            if let Some(end) = find_crlf(data, pos) {
                pos = end + 2;
            }
            break;
        }
        if pos + size + 2 > data.len() {
            return Err(HttpError::Truncated);
        }
        body.extend_from_slice(&data[pos..pos + size]);
        pos += size + 2; // chunk data + CRLF
    }
    Ok((body, pos))
}

fn find_crlf(data: &[u8], from: usize) -> Option<usize> {
    data[from..]
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|p| p + from)
}

/// A minimal HTTP client over a [`TcpTransport`].
pub struct HttpClient;

impl HttpClient {
    /// GET `http://host/path` (port 80, plain HTTP — no TLS).
    /// Reads until the body is complete or the stream ends.
    pub fn get<T: TcpTransport>(&self, tcp: &mut T, host_ip: Ipv4, host: &str, path: &str) -> Result<HttpResponse, &'static str> {
        tcp.connect(host_ip, 80)?;
        let req = build_get_request(host, path);
        tcp.send(req.as_bytes())?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = tcp.recv(&mut buf)?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            // Stop early once a complete response is buffered.
            if let Ok((_resp, consumed)) = parse_response(&raw) {
                if consumed >= raw.len() || parse_response(&raw).map(|(_, c)| c).unwrap_or(0) > 0 {
                    // If the body is fully present, parse_response
                    // succeeded with a complete body; if it was the
                    // no-length form it consumed everything, so the
                    // stream ending is the only signal — keep reading
                    // until recv returns 0 in that case.
                    let resp = parse_response(&raw).map_err(|_| "bad HTTP response")?.0;
                    let chunked = resp
                        .header("Transfer-Encoding")
                        .map(|v| v.eq_ignore_ascii_case("chunked"))
                        .unwrap_or(false);
                    let has_len = resp.header("Content-Length").is_some();
                    if chunked || has_len {
                        tcp.close();
                        return Ok(resp);
                    }
                }
            }
        }
        tcp.close();
        parse_response(&raw).map(|(r, _)| r).map_err(|_| "bad HTTP response")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::MockTcp;

    #[test]
    fn get_request_shape() {
        let req = build_get_request("example.com", "/index.html");
        assert!(req.starts_with("GET /index.html HTTP/1.1\r\n"));
        assert!(req.contains("Host: example.com\r\n"));
        assert!(req.contains("Connection: close\r\n"));
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn content_length_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let (resp, consumed) = parse_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.header("content-type"), Some("text/plain"));
        assert_eq!(resp.header("CONTENT-LENGTH"), Some("5"));
        assert_eq!(resp.body, b"hello");
        assert_eq!(consumed, raw.len() - 5); // "EXTRA" is not part of the body
    }

    #[test]
    fn chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (resp, _) = parse_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
    }

    #[test]
    fn chunked_with_extension_and_trailer() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=x\r\nabc\r\n0\r\nX-Trailer: y\r\n\r\n";
        // Trailer lines after the final chunk are consumed as part of
        // the terminating CRLF handling only up to the first CRLF;
        // the parser stops at the final chunk, which is correct for
        // our purposes (trailers are ignored).
        let (resp, _) = parse_response(raw).unwrap();
        assert_eq!(resp.body, b"abc");
    }

    #[test]
    fn no_length_body_is_rest_of_stream() {
        let raw = b"HTTP/1.0 200 OK\r\n\r\nplain body";
        let (resp, consumed) = parse_response(raw).unwrap();
        assert_eq!(resp.body, b"plain body");
        assert_eq!(consumed, raw.len());
    }

    #[test]
    fn parse_errors() {
        assert_eq!(parse_response(b"garbage"), Err(HttpError::Truncated));
        assert_eq!(parse_response(b"NOTHTTP 200 OK\r\n\r\n"), Err(HttpError::BadStatusLine));
        assert_eq!(parse_response(b"HTTP/1.1 ABC OK\r\n\r\n"), Err(HttpError::BadStatusCode));
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort"),
            Err(HttpError::Truncated)
        );
        assert_eq!(decode_chunked(b"zz\r\nabc\r\n0\r\n\r\n"), Err(HttpError::BadChunkSize));
    }

    #[test]
    fn client_get_over_mock_tcp() {
        let mut tcp = MockTcp::new();
        tcp.queue_bytes(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world");
        let resp = HttpClient.get(&mut tcp, [93, 184, 216, 34], "example.com", "/").unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        let sent = String::from_utf8(tcp.sent.clone()).unwrap();
        assert!(sent.starts_with("GET / HTTP/1.1\r\nHost: example.com\r\n"));
        assert!(tcp.closed);
    }

    #[test]
    fn client_get_chunked_over_mock_tcp() {
        let mut tcp = MockTcp::new();
        tcp.queue_bytes(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n");
        let resp = HttpClient.get(&mut tcp, [93, 184, 216, 34], "example.com", "/").unwrap();
        assert_eq!(resp.body, b"hello");
    }
}
