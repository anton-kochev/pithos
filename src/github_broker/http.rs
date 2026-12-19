//! Just enough HTTP/1.1 for one request per connection.

use std::io::{self, BufRead, Read, Write};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 96;
const MAX_CHUNK_LINE: usize = 1024;

#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, Vec<u8>)>,
}

impl Head {
    /// The single value of a header; `None` if absent or repeated.
    pub(crate) fn header(&self, name: &str) -> Option<&[u8]> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name));
        let first = values.next()?;
        values.next().is_none().then_some(first.1.as_slice())
    }

    pub(crate) fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    }

    pub(crate) fn body_framing(&self) -> Result<Framing, &'static str> {
        let chunked = match self.header("transfer-encoding") {
            None if self.has_header("transfer-encoding") => {
                return Err("repeated Transfer-Encoding");
            }
            None => false,
            Some(value) if value.eq_ignore_ascii_case(b"chunked") => true,
            Some(_) => return Err("unsupported Transfer-Encoding"),
        };
        let length = match self.header("content-length") {
            None if self.has_header("content-length") => return Err("repeated Content-Length"),
            None => None,
            Some(value) => Some(
                std::str::from_utf8(value)
                    .ok()
                    .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or("malformed Content-Length")?,
            ),
        };
        match (chunked, length) {
            (true, Some(_)) => Err("both Transfer-Encoding and Content-Length"),
            (true, None) => Ok(Framing::Chunked),
            (false, Some(length)) => Ok(Framing::Length(length)),
            (false, None) => Ok(Framing::Length(0)),
        }
    }

    pub(crate) fn expects_continue(&self) -> bool {
        self.header("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"100-continue"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framing {
    Length(u64),
    Chunked,
}

/// Read a request head. `Ok(None)` when the peer closed before sending one.
pub(crate) fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut raw = Vec::new();
    loop {
        let before = raw.len();
        let read = reader
            .take((MAX_HEAD_BYTES + 1 - raw.len()) as u64)
            .read_until(b'\n', &mut raw)?;
        if read == 0 {
            return if raw.is_empty() {
                Ok(None)
            } else {
                Err(invalid("connection closed inside the request head"))
            };
        }
        if raw.len() > MAX_HEAD_BYTES {
            return Err(invalid("request head too large"));
        }
        let line = &raw[before..];
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(&raw) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return Err(invalid("malformed request head")),
    }
    if request.version != Some(1) {
        return Err(invalid("only HTTP/1.1 is supported"));
    }
    Ok(Some(Head {
        method: request.method.unwrap_or_default().to_owned(),
        target: request.path.unwrap_or_default().to_owned(),
        headers: request
            .headers
            .iter()
            .map(|h| (h.name.to_owned(), h.value.to_owned()))
            .collect(),
    }))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A request body, decoded from its framing.
pub(crate) enum BodyReader<R> {
    Length(io::Take<R>),
    Chunked(Chunked<R>),
}

impl<R: BufRead> BodyReader<R> {
    pub(crate) fn new(reader: R, framing: Framing) -> Self {
        match framing {
            Framing::Length(length) => Self::Length(reader.take(length)),
            Framing::Chunked => Self::Chunked(Chunked {
                inner: reader,
                remaining: 0,
                done: false,
            }),
        }
    }
}

impl<R> BodyReader<R> {
    /// The connection under the body, for answering mid-way.
    pub(crate) fn get_mut(&mut self) -> &mut R {
        match self {
            Self::Length(reader) => reader.get_mut(),
            Self::Chunked(reader) => &mut reader.inner,
        }
    }
}

impl<R: BufRead> Read for BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Length(reader) => {
                let limit = reader.limit();
                let read = reader.read(buf)?;
                if read == 0 && limit > 0 && !buf.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(read)
            }
            Self::Chunked(reader) => reader.read(buf),
        }
    }
}

pub(crate) struct Chunked<R> {
    inner: R,
    remaining: u64,
    done: bool,
}

impl<R: BufRead> Chunked<R> {
    fn line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        (&mut self.inner)
            .take(MAX_CHUNK_LINE as u64)
            .read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Err(invalid("malformed chunk"));
        }
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
        Ok(line)
    }
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let line = self.line()?;
            let size = line.split(|b| *b == b';').next().unwrap_or_default();
            let size = std::str::from_utf8(size)
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 16)
                .and_then(|s| u64::from_str_radix(s, 16).ok())
                .ok_or_else(|| invalid("malformed chunk size"))?;
            if size == 0 {
                // Trailers, then the empty line.
                let mut trailers = 0;
                while !self.line()?.is_empty() {
                    trailers += 1;
                    if trailers > 64 {
                        return Err(invalid("too many trailers"));
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let want = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buf[..want])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= read as u64;
        if self.remaining == 0 && !self.line()?.is_empty() {
            return Err(invalid("malformed chunk end"));
        }
        Ok(read)
    }
}

/// Read a whole body, refusing one larger than `limit`.
pub(crate) fn read_body(body: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    body.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "request body too large",
        ));
    }
    Ok(bytes)
}

/// Write a complete response that ends the connection.
pub(crate) fn respond(
    out: &mut impl Write,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    out.write_all(head.as_bytes())?;
    out.write_all(body)?;
    out.flush()
}

pub(crate) fn reason(status: u16) -> &'static str {
    ureq::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Unknown")
}

/// Hop-by-hop and framing headers the broker sets itself.
pub(crate) fn hop_by_hop(name: &str) -> bool {
    [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ]
    .iter()
    .any(|hop| name.eq_ignore_ascii_case(hop))
}

pub(crate) fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Compare secrets without stopping at the first difference.
pub(crate) fn same_secret(expected: &[u8], supplied: &[u8]) -> bool {
    expected.len() == supplied.len()
        && expected
            .iter()
            .zip(supplied)
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &str) -> io::Result<Option<Head>> {
        read_head(&mut io::Cursor::new(text.as_bytes().to_vec()))
    }

    #[test]
    fn heads_parse_and_stop_at_the_blank_line() {
        let mut reader = io::Cursor::new(
            b"POST /x HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\n\r\nabc".to_vec(),
        );
        let parsed = read_head(&mut reader).unwrap().unwrap();
        assert_eq!(
            (parsed.method.as_str(), parsed.target.as_str()),
            ("POST", "/x")
        );
        assert_eq!(parsed.body_framing(), Ok(Framing::Length(3)));
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "abc");
        assert!(head("").unwrap().is_none());
        assert!(head("GET / HTTP/1.0\r\n\r\n").is_err());
        assert!(head("GET / HTTP/1.1\r\nHost: a\r\n").is_err());
        assert!(
            head(&format!(
                "GET / HTTP/1.1\r\nX: {}\r\n\r\n",
                "a".repeat(MAX_HEAD_BYTES)
            ))
            .is_err()
        );
    }

    #[test]
    fn ambiguous_framing_is_refused() {
        for text in [
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length: +3\r\n\r\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
        ] {
            assert!(
                head(text).unwrap().unwrap().body_framing().is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn chunked_bodies_decode_with_extensions_and_trailers() {
        let raw = b"4;ext=1\r\nWiki\r\n5\r\npedia\r\n0\r\nTrailer: x\r\n\r\nNEXT".to_vec();
        let mut cursor = io::Cursor::new(raw);
        let mut body = BodyReader::new(&mut cursor, Framing::Chunked);
        assert_eq!(read_body(&mut body, 100).unwrap(), b"Wikipedia");
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"NEXT");
        for bad in [
            &b"zz\r\nab\r\n0\r\n\r\n"[..],
            b"2\r\nabX\r\n0\r\n\r\n",
            b"5\r\nab",
        ] {
            let mut body = BodyReader::new(io::Cursor::new(bad.to_vec()), Framing::Chunked);
            assert!(read_body(&mut body, 100).is_err(), "{bad:?}");
        }
        let mut short = BodyReader::new(io::Cursor::new(b"ab".to_vec()), Framing::Length(3));
        assert!(read_body(&mut short, 100).is_err());
        let mut big = BodyReader::new(io::Cursor::new(b"abcd".to_vec()), Framing::Length(4));
        assert_eq!(
            read_body(&mut big, 3).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        let mut big = BodyReader::new(
            io::Cursor::new(b"4\r\nabcd\r\n0\r\n\r\n".to_vec()),
            Framing::Chunked,
        );
        assert_eq!(
            read_body(&mut big, 3).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        let mut bad = BodyReader::new(io::Cursor::new(b"zz\r\n".to_vec()), Framing::Chunked);
        assert_eq!(
            read_body(&mut bad, 100).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn chunked_trailers_are_capped() {
        let body = |count: usize| {
            let mut raw = b"1\r\na\r\n0\r\n".to_vec();
            raw.extend(b"T: x\r\n".repeat(count));
            raw.extend(b"\r\n");
            BodyReader::new(io::Cursor::new(raw), Framing::Chunked)
        };
        assert_eq!(read_body(&mut body(64), 100).unwrap(), b"a");
        assert!(read_body(&mut body(65), 100).is_err());
    }

    #[test]
    fn base64_matches_known_vectors() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("pithos:abc", "cGl0aG9zOmFiYw=="),
        ] {
            assert_eq!(base64(input.as_bytes()), output);
        }
    }
}
