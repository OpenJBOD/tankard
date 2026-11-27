//! Stateful mock of the Tank HTTP API for tests: bearer auth, power, the whole
//! `environment` block, duty and uptime. Every request is logged. Faults are
//! injected with methods (`reboot`, `set_fail500`, `set_drop`, `set_silent`).
//! Plain HTTP, or HTTPS with a caller-supplied rustls server config.

use serde_json::{Map, Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One request the mock received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub method: String,
    pub path: String,
    pub body: String,
    pub content_type: String,
    /// True when the bearer token matched.
    pub authorized: bool,
}

/// A write request the mock parsed the way the firmware does. A body it
/// cannot parse is answered 400 and not recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admin {
    Led {
        beacon: bool,
    },
    FanSet {
        percent: u8,
    },
    FanCalibrate {
        action: String,
    },
    TokenCreate {
        label: String,
    },
    TokenDelete {
        id: String,
    },
    User {
        action: String,
        username: String,
        password: Option<String>,
    },
    Restore {
        bytes: Vec<u8>,
    },
    Firmware {
        bytes: Vec<u8>,
    },
    Certificates {
        certificate: Vec<u8>,
        private_key: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Power endpoints answer 405 to GET, like the planned firmware change.
    pub power_post_only: bool,
}

#[derive(Debug)]
struct State {
    token: String,
    opts: Options,
    powered: bool,
    power_state: Option<String>,
    beacon: bool,
    duty_percent: u8,
    board_temp: f64,
    boot: Instant,
    /// Uptime already accrued at `boot`; a fresh mock starts an hour in so a reboot always lowers it.
    uptime_base_ms: u64,
    environment: Map<String, Value>,
    other_settings: Map<String, Value>,
    log: Vec<Logged>,
    admin: Vec<Admin>,
    fail500: bool,
    fan_fail500: bool,
    info_fail500: bool,
    tach_valid: bool,
    drop_conn: bool,
    silent: bool,
}

/// The `environment` block a fresh board reports.
pub fn default_environment() -> Map<String, Value> {
    let v = json!({
        "use_external_fan_control": false,
        "fan_update_interval_ms": 5000,
        "fan_hysteresis_percent": 5,
        "primary_temp_source": 0,
        "fan_curve": [
            {"temperature": 20.0, "fan_percent": 30},
            {"temperature": 40.0, "fan_percent": 50},
            {"temperature": 60.0, "fan_percent": 70},
            {"temperature": 80.0, "fan_percent": 90},
            {"temperature": 100.0, "fan_percent": 100}
        ],
        "fan_pwm_base_hz": 26000,
        "fan_pwm_divide": 1,
        "fan_tach_pulses_per_rev": 2,
        "fan_tach_edges": 0,
        "fan_tach_range": 1,
        "fan_min_drive_percent": 0,
        "fan_cal_min_spin_percent": 15,
        "fan_cal_max_rpm": 1490
    });
    v.as_object().cloned().unwrap_or_default()
}

pub struct Mock {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    tls: bool,
    bytes_in: Arc<AtomicUsize>,
    conns: Arc<(AtomicUsize, AtomicUsize)>,
    thread: Option<JoinHandle<()>>,
}

impl Mock {
    /// Start on an ephemeral loopback port. Requests need `Bearer <token>`.
    pub fn start(token: &str) -> std::io::Result<Mock> {
        Mock::start_with(token, Options::default())
    }

    pub fn start_with(token: &str, opts: Options) -> std::io::Result<Mock> {
        Mock::spawn(token, opts, None)
    }

    /// Serve HTTPS with `tls`. `bytes_received` counts request bytes that got
    /// past the handshake, so a refused client leaves it at zero.
    pub fn start_tls(token: &str, tls: Arc<rustls::ServerConfig>) -> std::io::Result<Mock> {
        Mock::spawn(token, Options::default(), Some(tls))
    }

    fn spawn(
        token: &str,
        opts: Options,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> std::io::Result<Mock> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            token: token.to_owned(),
            opts,
            powered: true,
            power_state: None,
            beacon: false,
            duty_percent: 25,
            board_temp: 31.5,
            boot: Instant::now(),
            uptime_base_ms: 3_600_000,
            environment: default_environment(),
            other_settings:
                json!({"network": {"hostname": "tank-mock"}, "console": {"uart_enabled": true}})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            log: Vec::new(),
            admin: Vec::new(),
            fail500: false,
            fan_fail500: false,
            info_fail500: false,
            tach_valid: true,
            drop_conn: false,
            silent: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let bytes_in = Arc::new(AtomicUsize::new(0));
        let conns = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let (st, sp, bytes, cn) = (state.clone(), stop.clone(), bytes_in.clone(), conns.clone());
        let is_tls = tls.is_some();
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if sp.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(conn) = conn {
                    cn.0.fetch_add(1, Ordering::SeqCst);
                    let (st, bytes, tls, cn) = (st.clone(), bytes.clone(), tls.clone(), cn.clone());
                    std::thread::spawn(move || {
                        let _ = match tls {
                            None => serve(Counted(conn, bytes), &st),
                            Some(cfg) => match rustls::ServerConnection::new(cfg) {
                                Ok(c) => {
                                    serve(Counted(rustls::StreamOwned::new(c, conn), bytes), &st)
                                }
                                Err(_) => Ok(()),
                            },
                        };
                        cn.1.fetch_add(1, Ordering::SeqCst);
                    });
                }
            }
        });
        Ok(Mock {
            addr,
            state,
            stop,
            tls: is_tls,
            bytes_in,
            conns,
            thread: Some(thread),
        })
    }

    pub fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}", self.addr)
    }

    /// Request bytes read from clients, after TLS decryption when serving HTTPS.
    pub fn bytes_received(&self) -> usize {
        self.bytes_in.load(Ordering::SeqCst)
    }

    /// Block until at least one connection was accepted and every accepted
    /// one has finished; panics on timeout.
    pub fn wait_idle(&self, timeout: Duration) {
        let end = Instant::now() + timeout;
        loop {
            let (a, f) = (
                self.conns.0.load(Ordering::SeqCst),
                self.conns.1.load(Ordering::SeqCst),
            );
            if a > 0 && a == f {
                return;
            }
            assert!(
                Instant::now() < end,
                "mock not idle: {a} accepted, {f} finished"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Every request received so far, oldest first.
    pub fn log(&self) -> Vec<Logged> {
        self.st().log.clone()
    }

    /// Parsed write requests, oldest first.
    pub fn admin(&self) -> Vec<Admin> {
        self.st().admin.clone()
    }

    /// Requests that changed or could change state (anything but GET).
    pub fn writes(&self) -> Vec<Logged> {
        self.log()
            .into_iter()
            .filter(|l| l.method != "GET")
            .collect()
    }

    pub fn environment(&self) -> Map<String, Value> {
        self.st().environment.clone()
    }

    pub fn set_environment(&self, env: Map<String, Value>) {
        self.st().environment = env;
    }

    pub fn set_external(&self, on: bool) {
        self.st()
            .environment
            .insert("use_external_fan_control".into(), json!(on));
    }

    pub fn set_powered(&self, on: bool) {
        self.st().powered = on;
    }

    /// Report this literal state string from `/api/status` and `/api/power`.
    pub fn set_power_state(&self, state: &str) {
        self.st().power_state = Some(state.to_owned());
    }

    pub fn powered(&self) -> bool {
        self.st().powered
    }

    pub fn set_board_temp(&self, c: f64) {
        self.st().board_temp = c;
    }

    /// Simulate a board reboot: uptime restarts and the duty drops to the
    /// init value of 25%. The external-control setting persists.
    pub fn reboot(&self) {
        let mut s = self.st();
        s.boot = Instant::now();
        s.uptime_base_ms = 0;
        s.duty_percent = 25;
    }

    pub fn set_tach_valid(&self, on: bool) {
        self.st().tach_valid = on;
    }
    pub fn set_fail500(&self, on: bool) {
        self.st().fail500 = on;
    }
    /// Fail only `GET /api/fan`.
    pub fn set_fan_fail(&self, on: bool) {
        self.st().fan_fail500 = on;
    }
    /// Fail only `GET /api/device_info`.
    pub fn set_info_fail(&self, on: bool) {
        self.st().info_fail500 = on;
    }
    pub fn set_drop(&self, on: bool) {
        self.st().drop_conn = on;
    }
    /// Accept connections and never answer.
    pub fn set_silent(&self, on: bool) {
        self.st().silent = on;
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

struct Reply {
    code: u16,
    ctype: &'static str,
    body: Vec<u8>,
}

fn js(code: u16, v: Value) -> Reply {
    Reply {
        code,
        ctype: "application/json",
        body: v.to_string().into_bytes(),
    }
}

struct Counted<S>(S, Arc<AtomicUsize>);

impl<S: Read> Read for Counted<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
}

impl<S: Write> Write for Counted<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn serve(mut conn: impl Read + Write, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(&mut conn);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(());
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let (mut auth, mut len, mut ctype) = (String::new(), 0usize, String::new());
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
                "content-type" => ctype = v.trim().to_owned(),
                "content-length" => len = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut raw = vec![0u8; len];
    reader.read_exact(&mut raw)?;
    let body = String::from_utf8_lossy(&raw).into_owned();
    drop(reader);
    let path = target.split_once('?').map_or(target.as_str(), |(p, _)| p);

    let reply = {
        let mut s = state.lock().unwrap();
        if s.drop_conn {
            return Ok(());
        }
        let authorized = auth == format!("Bearer {}", s.token);
        s.log.push(Logged {
            method: method.clone(),
            path: path.to_owned(),
            body: body.clone(),
            content_type: ctype.clone(),
            authorized,
        });
        if s.silent {
            drop(s);
            std::thread::sleep(Duration::from_secs(30));
            return Ok(());
        }
        if !authorized {
            js(401, json!({"status": "unauthorized"}))
        } else if s.fail500 {
            js(500, json!({"status": "error"}))
        } else {
            route(&mut s, &method, path, &body, &raw, &ctype)
        }
    };
    write!(
        conn,
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reply.code,
        reply.ctype,
        reply.body.len()
    )?;
    conn.write_all(&reply.body)
}

fn external(s: &State) -> bool {
    s.environment
        .get("use_external_fan_control")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn shown_duty(s: &State) -> u8 {
    if external(s) { s.duty_percent } else { 40 }
}

fn bad() -> Reply {
    js(400, json!({"status": "bad_request"}))
}

fn form_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.strip_prefix(key)?.strip_prefix('=')
}

fn multipart_part(raw: &[u8], boundary: &str, name: &str) -> Option<Vec<u8>> {
    let find = |h: &[u8], n: &[u8], from: usize| {
        h.get(from..)?
            .windows(n.len())
            .position(|w| w == n)
            .map(|i| i + from)
    };
    let delim = format!("--{boundary}").into_bytes();
    let head = format!("name=\"{name}\"").into_bytes();
    let mut at = 0;
    while let Some(start) = find(raw, &delim, at) {
        let hdr_end = find(raw, b"\r\n\r\n", start)?;
        let next = find(raw, &delim, hdr_end)?;
        if find(&raw[start..hdr_end], &head, 0).is_some() {
            return Some(raw[hdr_end + 4..next.checked_sub(2)?].to_vec());
        }
        at = next;
    }
    None
}

fn route(s: &mut State, method: &str, path: &str, body: &str, raw: &[u8], ctype: &str) -> Reply {
    let json_body = || serde_json::from_str::<Value>(body).ok();
    let text = |v: &Value, k: &str| v[k].as_str().map(str::to_owned);
    let uptime = s.uptime_base_ms + s.boot.elapsed().as_millis() as u64;
    let duty = shown_duty(s);
    let t = s.board_temp;
    match (method, path) {
        ("GET", "/api/status") => js(
            200,
            json!({
                "status": "success",
                "uptime": uptime,
                "temperature": {"valid": true, "active_source": "onboard",
                    "ds18b20": {"temperature": t, "valid": true},
                    "rp2040": {"temperature": 36.3, "valid": true}},
                "fan": {"valid": true, "rpm": 1200, "speed_percent": duty, "fault": false},
                "device": {"serial": "MOCK0000", "version": "0.0.0", "board_revision": "mock", "hostname": "tank-mock"},
                "power": {"state": power_state(s), "on_boot": false},
                "beacon": s.beacon
            }),
        ),
        ("GET", "/api/device_info") if s.info_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/device_info") => js(
            200,
            json!({
                "serial": "MOCK0000", "version": "0.0.0 (mock)", "firmware_version": "0.0.0",
                "bootloader_version": 1, "board_revision": "mock", "mac_address": "00:00:00:00:00:00"
            }),
        ),
        ("GET", "/api/power") => js(
            200,
            json!({"status": "power_status", "state": power_state(s)}),
        ),
        ("GET" | "POST", "/api/power/on" | "/api/power/off") => {
            if method == "GET" && s.opts.power_post_only {
                return js(405, json!({"status": "method_not_allowed"}));
            }
            s.powered = path.ends_with("/on");
            js(
                200,
                json!({"status": if s.powered { "power_on" } else { "power_off" }, "result": "success"}),
            )
        }
        ("POST", "/api/led") => {
            let Some(beacon) = json_body().and_then(|v| v["beacon"].as_bool()) else {
                return bad();
            };
            s.admin.push(Admin::Led { beacon });
            s.beacon = beacon;
            js(200, json!({"status": "success"}))
        }
        ("GET", "/api/temp") => js(
            200,
            json!({
                "status": "temp_reading", "primary_source": 0, "active_source": "onboard",
                "active_temperature": t,
                "ds18b20": {"temperature": t, "valid": true, "unit": "celsius"},
                "ds18b20_ext": {"temperature": 0.0, "valid": false, "present": false, "unit": "celsius"},
                "rp2040": {"temperature": 36.3, "valid": true, "unit": "celsius"}
            }),
        ),
        ("GET", "/api/fan") if s.fan_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/fan") => js(
            200,
            json!({
                "status": "fan_reading",
                "pwm": {"duty": 64, "percent": duty},
                "fan": {"rpm": if s.tach_valid { 1200 } else { 0 }, "tach_valid": s.tach_valid, "fault": !s.tach_valid, "stall": !s.tach_valid},
                "control": {"mode": if external(s) { "external" } else { "auto" }, "target_percent": 40},
                "initialized": true
            }),
        ),
        ("POST", "/api/fan/set") => {
            let Some(pct) = form_field(body, "percent").and_then(|v| v.parse::<u8>().ok()) else {
                return bad();
            };
            s.admin.push(Admin::FanSet { percent: pct });
            if external(s) {
                s.duty_percent = pct.min(100);
            }
            js(
                200,
                json!({"status": "fan_set_success", "pwm": {"percent": s.duty_percent}}),
            )
        }
        ("GET", "/api/fan/calibrate") => js(
            200,
            json!({"state": "idle", "phase": "idle", "progress_percent": 0, "result": null}),
        ),
        ("POST", "/api/fan/calibrate") => {
            let Some(action) = form_field(body, "action") else {
                return bad();
            };
            s.admin.push(Admin::FanCalibrate {
                action: action.to_owned(),
            });
            js(202, json!({"status": "calibration_started"}))
        }
        ("GET", "/api/settings") => {
            let mut all = s.other_settings.clone();
            all.insert("environment".into(), Value::Object(s.environment.clone()));
            js(200, Value::Object(all))
        }
        ("POST", "/api/settings") => {
            let Ok(Value::Object(posted)) = serde_json::from_str::<Value>(body) else {
                return js(400, json!({"status": "bad_json"}));
            };
            for (k, v) in posted {
                match (k.as_str(), v) {
                    // The firmware replaces the whole block it is handed.
                    ("environment", Value::Object(env)) => s.environment = env,
                    (_, Value::Object(o)) => {
                        s.other_settings.insert(k, Value::Object(o));
                    }
                    _ => {}
                }
            }
            js(
                200,
                json!({"status": "success", "message": "Settings updated successfully", "restart_required": false}),
            )
        }
        ("GET", "/api/settings/backup") => Reply {
            code: 200,
            ctype: "application/octet-stream",
            body: b"MOCKSETTINGS".to_vec(),
        },
        ("POST", "/api/settings/restore") => {
            s.admin.push(Admin::Restore {
                bytes: raw.to_vec(),
            });
            js(
                200,
                json!({"status": "restored", "bytes": raw.len(), "message": "rebooting to apply"}),
            )
        }
        ("GET", "/api/tokens") => js(200, json!([{"id": "ab12cd34", "label": "mock"}])),
        ("POST", "/api/tokens") => {
            let Some(label) = json_body().and_then(|v| text(&v, "label")) else {
                return bad();
            };
            s.admin.push(Admin::TokenCreate { label });
            js(
                200,
                json!({"success": true, "id": "ee00ff11", "token": "ee00ff11.mocksecret"}),
            )
        }
        ("DELETE", "/api/tokens") => {
            let Some(id) = json_body().and_then(|v| text(&v, "id")) else {
                return bad();
            };
            s.admin.push(Admin::TokenDelete { id });
            js(200, json!({"success": true}))
        }
        ("POST", "/api/users") => {
            let Some(v) = json_body() else {
                return bad();
            };
            let (Some(action), Some(username)) = (text(&v, "action"), text(&v, "username")) else {
                return bad();
            };
            let password = text(&v, "password");
            s.admin.push(Admin::User {
                action,
                username,
                password,
            });
            js(200, json!({"status": "success", "message": "ok"}))
        }
        ("POST", "/api/certificates/upload") => {
            let Some(boundary) = ctype.split_once("boundary=").map(|(_, b)| b) else {
                return bad();
            };
            let (Some(certificate), Some(private_key)) = (
                multipart_part(raw, boundary, "certificate"),
                multipart_part(raw, boundary, "private_key"),
            ) else {
                return bad();
            };
            s.admin.push(Admin::Certificates {
                certificate,
                private_key,
            });
            js(
                200,
                json!({"status": "success", "message": "stored", "certificate_size": 1, "private_key_size": 1}),
            )
        }
        ("POST", "/api/firmware") => {
            s.admin.push(Admin::Firmware {
                bytes: raw.to_vec(),
            });
            js(
                200,
                json!({"success": true, "bytes": raw.len(), "message": "rebooting to apply update"}),
            )
        }
        _ => js(404, json!({"status": "not_found"})),
    }
}

fn power_state(s: &State) -> String {
    s.power_state
        .clone()
        .unwrap_or_else(|| if s.powered { "on" } else { "off" }.to_owned())
}
