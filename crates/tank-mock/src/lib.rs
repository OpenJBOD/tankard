//! Stateful mock of the OpenJBOD Tank HTTP API for tankard tests.
//!
//! Plain HTTP on `std::net`, one thread per connection, `Connection: close`.
//! Serves the read endpoints v0.1 needs plus power and fan writes, and logs
//! every request so tests can assert on what was (and was not) sent.
//! Not a faithful firmware model: it covers what the tests exercise.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

/// One request the mock received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub method: String,
    pub path: String,
    pub body: String,
    /// True when the bearer token matched.
    pub authorized: bool,
}

#[derive(Debug)]
struct State {
    token: String,
    powered: bool,
    external: bool,
    duty_percent: u8,
    boot: Instant,
    log: Vec<Logged>,
}

pub struct Mock {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Mock {
    /// Start on an ephemeral loopback port. Requests need `Bearer <token>`.
    pub fn start(token: &str) -> std::io::Result<Mock> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            token: token.to_owned(),
            powered: true,
            external: false,
            duty_percent: 25,
            boot: Instant::now(),
            log: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if sp.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(conn) = conn {
                    let st = st.clone();
                    std::thread::spawn(move || {
                        let _ = serve(conn, &st);
                    });
                }
            }
        });
        Ok(Mock {
            addr,
            state,
            stop,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Every request received so far, oldest first.
    pub fn log(&self) -> Vec<Logged> {
        self.state.lock().unwrap().log.clone()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(mut conn: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Ok(());
    };
    let (method, path) = (method.to_owned(), path.to_owned());
    let (mut auth, mut len) = (String::new(), 0usize);
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            match k.to_ascii_lowercase().as_str() {
                "authorization" => auth = v.trim().to_owned(),
                "content-length" => len = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();

    let (code, reply) = {
        let mut s = state.lock().unwrap();
        let authorized = auth == format!("Bearer {}", s.token);
        s.log.push(Logged {
            method: method.clone(),
            path: path.clone(),
            body: body.clone(),
            authorized,
        });
        if authorized {
            route(&mut s, &method, &path, &body)
        } else {
            (401, json!({"status": "unauthorized"}))
        }
    };
    let text = reply.to_string();
    write!(
        conn,
        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )
}

fn route(s: &mut State, method: &str, path: &str, body: &str) -> (u16, Value) {
    let uptime = s.boot.elapsed().as_millis() as u64;
    match (method, path) {
        ("GET", "/api/status") => (
            200,
            json!({
                "status": "success",
                "uptime": uptime,
                "temperature": {"valid": true, "active_source": "onboard",
                    "ds18b20": {"temperature": 31.5, "valid": true},
                    "rp2040": {"temperature": 36.3, "valid": true}},
                "fan": {"valid": true, "rpm": 1200, "speed_percent": s.duty_percent, "fault": false},
                "device": {"serial": "MOCK0000", "version": "0.0.0", "board_revision": "mock", "hostname": "tank-mock"},
                "power": {"state": if s.powered { "on" } else { "off" }},
                "beacon": false
            }),
        ),
        ("GET", "/api/device_info") => (
            200,
            json!({
                "serial": "MOCK0000", "version": "0.0.0 (mock)", "firmware_version": "0.0.0",
                "bootloader_version": 1, "board_revision": "mock"
            }),
        ),
        ("GET", "/api/power") => (200, json!({"powered_on": s.powered})),
        ("GET", "/api/temp") => (
            200,
            json!({
                "status": "temp_reading", "primary_source": 0, "active_source": "onboard",
                "active_temperature": 31.5,
                "ds18b20": {"temperature": 31.5, "valid": true, "unit": "celsius"}
            }),
        ),
        ("GET", "/api/fan") => (
            200,
            json!({
                "status": "fan_reading",
                "pwm": {"percent": s.duty_percent},
                "fan": {"rpm": 1200, "tach_valid": true, "fault": false},
                "control": {"mode": if s.external { "external" } else { "auto" }, "target_percent": 40},
                "initialized": true
            }),
        ),
        ("POST", "/api/power/on") | ("POST", "/api/power/off") => {
            s.powered = path.ends_with("/on");
            (200, json!({"status": "success", "powered_on": s.powered}))
        }
        ("POST", "/api/fan/set") => {
            let pct = body
                .strip_prefix("percent=")
                .and_then(|v| v.parse::<u8>().ok())
                .unwrap_or(s.duty_percent);
            s.duty_percent = pct.min(100);
            (
                200,
                json!({"status": "fan_set_success", "pwm": {"percent": s.duty_percent}}),
            )
        }
        _ => (404, json!({"status": "not_found"})),
    }
}
