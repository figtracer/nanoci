//! Just enough HTTP/1.1 for the remote store: one request per connection, bodies sized by
//! Content-Length, no chunked encoding. Standard library only, like the rest of nanoci.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

pub const HEAD_BYTES_MAX: usize = 16 << 10;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// The first line and Content-Length of a request or response head.
fn read_head(reader: &mut impl BufRead) -> io::Result<(String, u64)> {
    let mut first = String::new();
    let mut total = 0usize;
    let mut len = 0u64;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take((HEAD_BYTES_MAX - total + 1) as u64)
            .read_line(&mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed in the head",
            ));
        }
        total += read;
        if total > HEAD_BYTES_MAX || !line.ends_with('\n') {
            return Err(invalid("head too long"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if first.is_empty() {
            if trimmed.is_empty() {
                continue;
            }
            first = trimmed.to_string();
            continue;
        }
        if trimmed.is_empty() {
            return Ok((first, len));
        }
        let (name, value) = trimmed
            .split_once(':')
            .ok_or_else(|| invalid("bad header"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            len = value.parse().map_err(|_| invalid("bad content-length"))?;
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(invalid("transfer-encoding is not supported"));
        }
    }
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

pub enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// A message body still on the wire: `len` bytes left to read from `reader`.
pub struct Incoming {
    pub reader: BufReader<TcpStream>,
    pub len: u64,
}

impl Incoming {
    /// The whole body, refusing anything over `max` bytes.
    pub fn bytes(mut self, max: u64) -> io::Result<Vec<u8>> {
        if self.len > max {
            return Err(invalid("body too large"));
        }
        let mut body = Vec::with_capacity(self.len as usize);
        (&mut self.reader).take(self.len).read_to_end(&mut body)?;
        if body.len() as u64 != self.len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short body"));
        }
        Ok(body)
    }

    /// Streams the body into `sink`, returning the bytes copied.
    pub fn copy_to(mut self, sink: &mut impl Write) -> io::Result<u64> {
        let copied = io::copy(&mut (&mut self.reader).take(self.len), sink)?;
        if copied != self.len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short body"));
        }
        Ok(copied)
    }
}

pub struct Response {
    pub status: u16,
    pub body: Incoming,
}

pub fn connect(addr: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::new(
        io::ErrorKind::NotFound,
        format!("{addr} resolves to nothing"),
    );
    for socket in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

pub fn request(addr: &str, method: &str, path: &str, body: Body) -> io::Result<Response> {
    let mut stream = connect(addr)?;
    let len = match &body {
        Body::Empty => 0,
        Body::Bytes(bytes) => bytes.len() as u64,
        Body::File(path) => std::fs::metadata(path)?.len(),
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    match body {
        Body::Empty => {}
        Body::Bytes(bytes) => stream.write_all(bytes)?,
        Body::File(path) => {
            let copied = io::copy(&mut File::open(path)?.take(len), &mut stream)?;
            if copied != len {
                return Err(invalid("file changed while sending"));
            }
        }
    }
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let (first, len) = read_head(&mut reader)?;
    let mut parts = first.splitn(3, ' ');
    let (Some(version), Some(status)) = (parts.next(), parts.next()) else {
        return Err(invalid("bad status line"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(invalid("not HTTP/1"));
    }
    let status = status.parse().map_err(|_| invalid("bad status"))?;
    // A HEAD response carries the length of a body it does not send.
    let len = if method == "HEAD" { 0 } else { len };
    Ok(Response {
        status,
        body: Incoming { reader, len },
    })
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Incoming,
}

pub fn read_request(stream: TcpStream) -> io::Result<Request> {
    let mut reader = BufReader::new(stream);
    let (first, len) = read_head(&mut reader)?;
    let mut parts = first.split(' ');
    let (Some(method), Some(path), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("bad request line"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(invalid("not HTTP/1"));
    }
    Ok(Request {
        method: method.to_string(),
        path: path.to_string(),
        body: Incoming { reader, len },
    })
}

/// Writes a response head for a body of `len` bytes, then `body` unless the request was HEAD.
pub fn respond(
    stream: &mut TcpStream,
    status: u16,
    len: u64,
    body: Body,
    head_only: bool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
        reason(status)
    );
    stream.write_all(head.as_bytes())?;
    if !head_only {
        match body {
            Body::Empty => {}
            Body::Bytes(bytes) => stream.write_all(bytes)?,
            Body::File(path) => {
                io::copy(&mut File::open(path)?.take(len), stream)?;
            }
        }
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_parses_length_and_rejects_chunked() {
        let mut ok = &b"PUT /x HTTP/1.1\r\nHost: a\r\ncontent-length: 12\r\n\r\nrest"[..];
        assert_eq!(
            read_head(&mut ok).unwrap(),
            ("PUT /x HTTP/1.1".to_string(), 12)
        );
        let mut chunked = &b"PUT /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"[..];
        assert!(read_head(&mut chunked).is_err());
        let mut eof = &b"GET /x HTTP/1.1\r\n"[..];
        assert!(read_head(&mut eof).is_err());
        let long = format!(
            "GET /x HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(HEAD_BYTES_MAX)
        );
        assert!(read_head(&mut long.as_bytes()).is_err());
    }
}
