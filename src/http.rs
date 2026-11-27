//! Hand-written HTTP/1.1 server (replaces hyper + axum).
//!
//! Memory model: an idle keep-alive connection is one small tokio task holding the `TcpStream`, an
//! empty `Vec` and an `Arc` of the state. It owns no read or write buffer. When the socket becomes
//! readable, the bytes are read into a 64 KB buffer shared by every connection on the same worker
//! thread (a `thread_local!`, borrowed only between two awaits), parsed with `httparse` (no
//! allocation), and turned into a small owned `Request`. Only the rare request that arrives split
//! over several reads gets copied into the connection's own `pending` buffer. The handler future is
//! boxed, so its (large) state exists only while a request is in flight, not for the connection's
//! whole life.

use std::{cell::RefCell, io::Write as _, time::Duration};

use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};

use crate::{SharedState, gzip, routes::{self, Route}};

/// Per-thread read buffer, shared by all connections on that thread.
const READ_BUF: usize = 64 * 1024;
/// Largest request (head + body) we accept. Bodies over 16 KB are out of scope in SPEC.md.
const MAX_REQUEST: usize = 64 * 1024;
const MAX_HEADERS: usize = 32;

thread_local! {
    static READ: RefCell<Box<[u8]>> = RefCell::new(vec![0u8; READ_BUF].into_boxed_slice());
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Other,
}

/// A parsed request, owning only what the handler needs.
pub struct Request {
    pub route: Route,
    /// `Authorization` header value; only kept on routes that check auth.
    pub auth: Option<String>,
    /// `Content-Type` is `application/json` (parameters ignored).
    pub json: bool,
    /// Request body; only kept on routes that read it.
    pub body: Vec<u8>,
    /// Client sent `Accept-Encoding: gzip`.
    pub gzip: bool,
    /// Close the connection after the response (`Connection: close`, or HTTP/1.0 without keep-alive).
    pub close: bool,
}

/// A response: status code and an uncompressed JSON body.
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json<T: serde::Serialize>(status: u16, value: &T) -> Response {
        Response { status, body: serde_json::to_vec(value).expect("JSON serialization") }
    }
}

enum Parsed {
    Done(Request, usize),
    Partial,
    /// Unusable request: answer with this status and close.
    Error(u16, &'static str),
}

/// Accept connections on one listener forever, one task per connection.
pub async fn accept_loop(listener: TcpListener, state: SharedState) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                crate::net::on_accept(&stream); // TCP_QUICKACK off
                tokio::spawn(serve_conn(stream, state.clone()));
            }
            // EMFILE/ENFILE/ECONNABORTED...: back off a little instead of spinning.
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn serve_conn(mut stream: TcpStream, state: SharedState) {
    // Bytes of a request that arrived split over several reads (empty, so unallocated, almost always).
    let mut pending: Vec<u8> = Vec::new();
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        let mut requests: Vec<Request> = Vec::new();
        let mut fatal: Option<(u16, &'static str)> = None;
        // Read and parse without awaiting, so the thread-local buffer is never held across an await.
        let eof = READ.with(|cell| {
            let mut buf = cell.borrow_mut();
            match stream.try_read(&mut buf[..]) {
                Ok(0) => true,
                Ok(n) => {
                    crate::net::after_read(&stream); // TCP_QUICKACK=read: off again after every read
                    if pending.is_empty() {
                        let used = parse_all(&buf[..n], &mut requests, &mut fatal);
                        if used < n {
                            pending.extend_from_slice(&buf[used..n]);
                        }
                    } else {
                        pending.extend_from_slice(&buf[..n]);
                        let used = parse_all(&pending, &mut requests, &mut fatal);
                        pending.drain(..used);
                        if pending.is_empty() {
                            pending = Vec::new(); // give the memory back
                        }
                    }
                    false
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
                Err(_) => true,
            }
        });

        for req in requests {
            let (gzip, close) = (req.gzip, req.close);
            // Boxed: the handler's state lives on the heap only while this request is in flight.
            let resp = Box::pin(routes::handle(&state, req)).await;
            let out = encode(resp, gzip, close);
            if stream.write_all(out.bytes()).await.is_err() || close {
                return;
            }
        }
        if let Some((status, message)) = fatal {
            let body = Response::json(status, &crate::error::ErrorBody { error: message });
            let _ = stream.write_all(encode(body, false, true).bytes()).await;
            return;
        }
        if eof {
            return;
        }
    }
}

/// Parse every complete request in `buf` (pipelining), returning how many bytes were used.
fn parse_all(buf: &[u8], out: &mut Vec<Request>, fatal: &mut Option<(u16, &'static str)>) -> usize {
    let mut used = 0;
    while used < buf.len() {
        match parse(&buf[used..]) {
            Parsed::Done(req, n) => {
                used += n;
                let close = req.close;
                out.push(req);
                if close {
                    return buf.len(); // nothing after a closing request is read
                }
            }
            Parsed::Partial => break,
            Parsed::Error(status, message) => {
                *fatal = Some((status, message));
                return buf.len();
            }
        }
    }
    used
}

fn parse(buf: &[u8]) -> Parsed {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    let head_len = match req.parse(buf) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) if buf.len() < MAX_REQUEST => return Parsed::Partial,
        Ok(httparse::Status::Partial) => return Parsed::Error(431, "request header too large"),
        Err(_) => return Parsed::Error(400, "bad request"),
    };
    let method = match req.method {
        Some("GET") => Method::Get,
        Some("POST") => Method::Post,
        _ => Method::Other,
    };
    let path = req.path.unwrap_or("/");
    let path = path.split_once('?').map_or(path, |(p, _)| p);
    let route = routes::route(method, path);

    let mut content_length = 0usize;
    let mut close = req.version == Some(0); // HTTP/1.0 closes unless it asks for keep-alive
    let (mut gzip, mut json, mut auth) = (false, false, None);
    for h in req.headers.iter() {
        let name = h.name;
        if name.eq_ignore_ascii_case("content-length") {
            match std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok()) {
                Some(n) => content_length = n,
                None => return Parsed::Error(400, "bad request"),
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Parsed::Error(501, "chunked request bodies are not supported");
        } else if name.eq_ignore_ascii_case("connection") {
            if contains_ignore_case(h.value, b"close") {
                close = true;
            } else if contains_ignore_case(h.value, b"keep-alive") {
                close = false;
            }
        } else if name.eq_ignore_ascii_case("accept-encoding") {
            gzip = contains_ignore_case(h.value, b"gzip");
        } else if name.eq_ignore_ascii_case("content-type") {
            let mime = h.value.split(|&b| b == b';').next().unwrap_or(b"");
            json = mime.trim_ascii().eq_ignore_ascii_case(b"application/json");
        } else if name.eq_ignore_ascii_case("authorization") && auth.is_none() && route.needs_auth() {
            // Like http's HeaderValue::to_str: only visible ASCII (and tab) counts as a value.
            if h.value.iter().all(|&b| b == b'\t' || (0x20..0x7f).contains(&b)) {
                auth = Some(String::from_utf8_lossy(h.value).into_owned());
            }
        }
    }

    let total = head_len + content_length;
    if total > MAX_REQUEST {
        return Parsed::Error(413, "request too large");
    }
    if buf.len() < total {
        return Parsed::Partial;
    }
    let body = if route.reads_body() { buf[head_len..total].to_vec() } else { Vec::new() };
    Parsed::Done(Request { route, auth, json, body, gzip, close }, total)
}

fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// Room kept in front of the body for the status line and headers. The body (gzipped or plain) is
/// written first, at this offset; the headers are written last, once the final length is known,
/// right-aligned against the body. So a compressed body is never copied after compression.
const HEAD_ROOM: usize = 192;

/// A ready-to-send response: `buf[start..]` is the status line, headers and body.
struct Encoded {
    buf: Vec<u8>,
    start: usize,
}

impl Encoded {
    fn bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

/// Status line + headers + body (gzipped when the client accepts it and it's worth it), in one buffer.
fn encode(resp: Response, accepts_gzip: bool, close: bool) -> Encoded {
    let compressed = gzip::wanted(accepts_gzip, resp.body.len());
    let mut buf = Vec::with_capacity(HEAD_ROOM + resp.body.len() + 64);
    buf.resize(HEAD_ROOM, 0);
    if compressed {
        gzip::compress_into(&resp.body, &mut buf);
    } else {
        buf.extend_from_slice(&resp.body);
    }
    let body_len = buf.len() - HEAD_ROOM;

    let mut head = [0u8; HEAD_ROOM];
    let mut w = &mut head[..];
    let _ = write!(
        w,
        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
        resp.status,
        reason(resp.status),
        body_len
    );
    if compressed {
        let _ = w.write_all(b"content-encoding: gzip\r\nvary: accept-encoding\r\n");
    }
    if close {
        let _ = w.write_all(b"connection: close\r\n");
    }
    let _ = w.write_all(b"\r\n");
    let head_len = HEAD_ROOM - w.len();
    let start = HEAD_ROOM - head_len;
    buf[start..HEAD_ROOM].copy_from_slice(&head[..head_len]);
    Encoded { buf, start }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "",
    }
}
