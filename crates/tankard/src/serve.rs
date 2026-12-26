//! `GET /metrics` on std's TcpListener: one thread, one connection at a time.

use crate::daemon::{log, news};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const MAX_HEAD: u64 = 8 * 1024;
/// For the whole connection, reading and writing together.
const DEADLINE: Duration = Duration::from_secs(2);
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// The metrics text of the last poll; empty until the first one ends.
#[derive(Clone, Default)]
pub struct Page(Arc<Mutex<Option<Arc<str>>>>);

impl Page {
    pub fn set(&self, body: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(body.into());
    }

    fn get(&self) -> Option<Arc<str>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Bind `addr` and serve `page` from a thread. Returns the bound address.
pub fn start(addr: SocketAddr, page: Page) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr)?;
    let bound = listener.local_addr()?;
    std::thread::Builder::new()
        .name("metrics".into())
        .spawn(move || accept_loop(&listener, &page))?;
    Ok(bound)
}

fn accept_loop(listener: &TcpListener, page: &Page) {
    let mut failing = BTreeMap::new();
    loop {
        let conn = listener.accept();
        let e = conn.as_ref().err().map(ToString::to_string);
        if news(&mut failing, "accept", e.as_deref()) {
            log(
                4,
                &format!("metrics accept failed: {}", e.unwrap_or_default()),
            );
        }
        match conn {
            // An error here is the client's: it was slow, or went away.
            Ok((stream, _)) => drop(answer(stream, page)),
            Err(_) => std::thread::sleep(ACCEPT_BACKOFF),
        }
    }
}

/// A stream whose reads and writes all end by `until`.
struct Bounded {
    stream: TcpStream,
    until: Instant,
}

impl Bounded {
    fn left(&self) -> io::Result<Option<Duration>> {
        match self.until.saturating_duration_since(Instant::now()) {
            Duration::ZERO => Err(io::ErrorKind::TimedOut.into()),
            left => Ok(Some(left)),
        }
    }
}

impl Read for Bounded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        self.stream.read(buf)
    }
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn answer(stream: TcpStream, page: &Page) -> io::Result<()> {
    let mut conn = Bounded {
        stream,
        until: Instant::now() + DEADLINE,
    };
    let request = request_line(&mut conn)?;
    let mut words = request.split_whitespace();
    let method = words.next().unwrap_or_default();
    let path = words.next().and_then(|t| t.split('?').next());
    let body = page.get();
    // Errors have no body, which is also right for HEAD.
    let (status, extra, body) = match (method, path, &body) {
        (_, None, _) => ("400 Bad Request", "", ""),
        ("GET", Some("/metrics"), Some(b)) => ("200 OK", "", &**b),
        ("GET", Some("/metrics"), None) => ("503 Service Unavailable", "", ""),
        (_, Some("/metrics"), _) => ("405 Method Not Allowed", "Allow: GET\r\n", ""),
        _ => ("404 Not Found", "", ""),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(&[head.as_bytes(), body.as_bytes()].concat())
}

/// Read the whole head, so that closing does not reset the connection; return its first line.
fn request_line(conn: &mut Bounded) -> io::Result<String> {
    let mut head = BufReader::new(conn.take(MAX_HEAD));
    let mut first = None;
    loop {
        let mut line = String::new();
        if head.read_line(&mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line.trim_end().is_empty() {
            return Ok(first.unwrap_or_default());
        }
        first.get_or_insert(line);
    }
}
