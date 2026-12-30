//! Stateful mock of the Tank HTTP API for tests: bearer auth, power, the
//! `environment` block, calibration state, probes, duty, uptime and external-control
//! expiry. Every request is logged. Faults are injected with methods (`reboot`,
//! `set_fail500`, `set_fan_set_fail`, `set_drop`, `set_save_fail`, ...).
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
    /// Answer like release v1.0.0-rc: short `/api/fan` and `environment`
    /// bodies, and no calibration endpoint.
    pub v1_0_0_rc: bool,
    /// Answer like Tank `main` before `fan_external_timeout_s` was added.
    pub no_external_timeout: bool,
}

/// What changes on the board right after it saved a settings POST.
#[derive(Debug, Clone, Default)]
pub struct AfterPost {
    /// Merged into the `environment` block.
    pub environment: Map<String, Value>,
    /// New `state` of `GET /api/fan/calibrate`.
    pub calibration: Option<String>,
    /// `GET /api/settings` answers 500 from then on.
    pub fail_settings: bool,
}

#[derive(Debug)]
struct State {
    token: String,
    opts: Options,
    powered: bool,
    power_state: Option<String>,
    beacon: bool,
    duty_percent: u8,
    /// Last successful fan set since boot, for `fan_external_timeout_s`.
    fan_set_at: Option<Instant>,
    board_temp: f64,
    /// Overrides the `active_source` the probes and settings give.
    temp_source: Option<String>,
    onboard_valid: bool,
    header_temp: Option<f64>,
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
    temp_fail500: bool,
    settings_fail500: bool,
    fan_set_fail: Option<u16>,
    calibration: String,
    calibration_fail500: bool,
    before_post: Map<String, Value>,
    after_post: AfterPost,
    save_fail: Option<String>,
    lose_settings_reply: bool,
    tach_valid: bool,
    fan_valid: bool,
    drop_conn: bool,
    drop_next: usize,
    silent: bool,
}

/// The `environment` block a fresh board reports.
pub fn default_environment() -> Map<String, Value> {
    let v = json!({
        "use_external_fan_control": false,
        "fan_external_timeout_s": 0,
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

/// The `environment` keys v1.0.0-rc has.
const RC_ENVIRONMENT: [&str; 5] = [
    "use_external_fan_control",
    "fan_update_interval_ms",
    "fan_hysteresis_percent",
    "primary_temp_source",
    "fan_curve",
];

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
        let mut environment = default_environment();
        if opts.v1_0_0_rc {
            environment.retain(|k, _| RC_ENVIRONMENT.contains(&k.as_str()));
        }
        if opts.no_external_timeout {
            environment.remove("fan_external_timeout_s");
        }
        let state = Arc::new(Mutex::new(State {
            token: token.to_owned(),
            opts,
            powered: true,
            power_state: None,
            beacon: false,
            duty_percent: 25,
            fan_set_at: None,
            board_temp: 31.5,
            temp_source: None,
            onboard_valid: true,
            header_temp: None,
            boot: Instant::now(),
            uptime_base_ms: 3_600_000,
            environment,
            other_settings: json!({
                "network": {"hostname": "tank-mock", "ip_method": "dhcp", "ipv6_mode": "slaac"},
                "power": {"ignore_power_switch": false, "on_boot": false, "on_boot_delay": 0,
                    "follow_usb": false, "follow_usb_delay": 0},
                "http": {"enable_http": true, "enable_https": false, "http_port": 80,
                    "https_port": 443, "use_custom_certificates": false},
                "console": {"uart_enabled": true, "usb_enabled": true}
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            log: Vec::new(),
            admin: Vec::new(),
            fail500: false,
            fan_fail500: false,
            info_fail500: false,
            temp_fail500: false,
            settings_fail500: false,
            fan_set_fail: None,
            calibration: "idle".to_owned(),
            calibration_fail500: false,
            before_post: Map::new(),
            after_post: AfterPost::default(),
            save_fail: None,
            lose_settings_reply: false,
            tach_valid: true,
            fan_valid: true,
            drop_conn: false,
            drop_next: 0,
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

    /// Set or, with `None`, remove one `environment` key.
    pub fn set_env(&self, key: &str, value: Option<Value>) {
        let mut s = self.st();
        match value {
            Some(v) => s.environment.insert(key.to_owned(), v),
            None => s.environment.remove(key),
        };
    }

    /// Another client's write: merged into the `environment` block just before
    /// the next settings POST is handled.
    pub fn change_before_post(&self, env: Map<String, Value>) {
        self.st().before_post = env;
    }

    /// Applied once, just after the next settings POST is handled.
    pub fn change_after_post(&self, change: AfterPost) {
        self.st().after_post = change;
    }

    /// Saving a new value of this `environment` key fails: the POST answers
    /// 500, and the keys the firmware saves before it are kept.
    pub fn set_save_fail(&self, key: Option<&str>) {
        self.st().save_fail = key.map(str::to_owned);
    }

    /// Handle settings POSTs but close the connection without a reply.
    pub fn set_lose_settings_reply(&self, on: bool) {
        self.st().lose_settings_reply = on;
    }

    /// Fail only `GET /api/settings`.
    pub fn set_settings_fail(&self, on: bool) {
        self.st().settings_fail500 = on;
    }

    /// Answer `POST /api/fan/set` with this code and an error status.
    pub fn set_fan_set_fail(&self, code: Option<u16>) {
        self.st().fan_set_fail = code;
    }

    /// `state` of `GET /api/fan/calibrate`; "running" also shows in `/api/fan`.
    pub fn set_calibration(&self, state: &str) {
        self.st().calibration = state.to_owned();
    }

    /// Fail only `GET /api/fan/calibrate`.
    pub fn set_calibration_fail(&self, on: bool) {
        self.st().calibration_fail500 = on;
    }

    /// Fail only `GET /api/temp`.
    pub fn set_temp_fail(&self, on: bool) {
        self.st().temp_fail500 = on;
    }

    pub fn set_onboard_valid(&self, on: bool) {
        self.st().onboard_valid = on;
    }

    /// Connect a header probe that reads this, or with `None` remove it.
    pub fn set_header_temp(&self, c: Option<f64>) {
        self.st().header_temp = c;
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

    /// `active_source` of `/api/temp`; "none" reads 0.0, as with no working probe.
    pub fn set_temp_source(&self, source: &str) {
        self.st().temp_source = Some(source.to_owned());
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
        s.fan_set_at = None;
    }

    pub fn set_tach_valid(&self, on: bool) {
        self.st().tach_valid = on;
    }
    /// Off: the board cannot read its fan controller, so `/api/status` says
    /// `valid: false` with zeros and `/api/fan` answers 500.
    pub fn set_fan_valid(&self, on: bool) {
        self.st().fan_valid = on;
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
    /// Close the connection on the next `n` requests, without an answer.
    pub fn drop_next(&self, n: usize) {
        self.st().drop_next = n;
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
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    let reply = {
        let mut s = state.lock().unwrap();
        if s.drop_conn {
            return Ok(());
        }
        if s.drop_next > 0 {
            s.drop_next -= 1;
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
        let public = method == "POST" && matches!(path, "/api/login" | "/api/logout");
        if !authorized && !public {
            js(401, json!({"error": "unauthorized"}))
        } else if s.fail500 {
            js(500, json!({"status": "error"}))
        } else {
            let reply = route(&mut s, &method, path, query, &body, &raw, &ctype);
            if s.lose_settings_reply && (method.as_str(), path) == ("POST", "/api/settings") {
                return Ok(());
            }
            reply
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

/// A nonzero `fan_external_timeout_s` with no fan set inside it: the board's
/// own curve has taken over.
fn expired(s: &State) -> bool {
    let secs = s
        .environment
        .get("fan_external_timeout_s")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    secs > 0
        && s.fan_set_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(secs))
}

fn control_mode(s: &State) -> &'static str {
    if s.calibration == "running" {
        "calibrating"
    } else if external(s) && expired(s) {
        "external-expired"
    } else if external(s) {
        "external"
    } else {
        "auto"
    }
}

fn shown_duty(s: &State) -> u8 {
    if external(s) && !expired(s) {
        s.duty_percent
    } else {
        40
    }
}

/// The probe the fan loop uses and its reading: the chosen one, else the other
/// one, else the chip's own sensor.
fn active_probe(s: &State) -> (&str, f64) {
    let onboard = s.onboard_valid.then_some(("onboard", s.board_temp));
    let header = s.header_temp.map(|t| ("header", t));
    let probe = if s.environment.get("primary_temp_source") == Some(&json!(1)) {
        header.or(onboard)
    } else {
        onboard.or(header)
    };
    let (name, t) = probe.unwrap_or(("rp2040", 36.3));
    match s.temp_source.as_deref() {
        Some("none") => ("none", 0.0),
        Some(name) => (name, t),
        None => (name, t),
    }
}

/// The `environment` keys the firmware takes from a POST, in the order it saves
/// them. `fan_cal_*` are read-only.
const SAVE_ORDER: [&str; 12] = [
    "use_external_fan_control",
    "fan_external_timeout_s",
    "fan_update_interval_ms",
    "fan_hysteresis_percent",
    "primary_temp_source",
    "fan_pwm_base_hz",
    "fan_pwm_divide",
    "fan_tach_pulses_per_rev",
    "fan_tach_edges",
    "fan_tach_range",
    "fan_min_drive_percent",
    "fan_curve",
];

/// `new` as the firmware parses and stores it over `old`; `None` when its parser
/// fails, which fails the whole body. Narrow fields wrap: 300% is stored as 44%.
fn parse_env(key: &str, old: &Value, new: &Value) -> Option<Value> {
    let int = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
    match key {
        "use_external_fan_control" => new.as_bool().map(Value::from),
        "fan_external_timeout_s" | "fan_update_interval_ms" | "fan_pwm_base_hz" => {
            int(new).map(|n| json!(n as u32))
        }
        "fan_curve" => {
            // Points left out keep their value, by position.
            let mut points = old.as_array()?.clone();
            for (i, p) in new.as_array()?.iter().enumerate() {
                let point = points.get_mut(i)?;
                let p = p.as_object()?;
                if let Some(t) = p.get("temperature") {
                    // Read back with one decimal.
                    point["temperature"] = json!((t.as_f64()? * 10.0).round() / 10.0);
                }
                if let Some(n) = p.get("fan_percent") {
                    point["fan_percent"] = json!(int(n)? as u8);
                }
            }
            Some(Value::Array(points))
        }
        _ => int(new).map(|n| json!(n as u8)),
    }
}

/// A posted `environment` block. Like the firmware it merges: a key left out
/// keeps its value, and unknown and read-only keys are ignored. The firmware's
/// range checks on the PWM and tach keys are not modelled.
fn post_environment(s: &mut State, posted: &Map<String, Value>) -> Result<(), Reply> {
    let bad_json = || js(400, json!({"status": "error", "error": "bad_json"}));
    let failed = || {
        js(
            500,
            json!({"status": "settings_error", "error": "Failed to save settings"}),
        )
    };
    let mut parsed = Vec::new();
    for key in SAVE_ORDER {
        // A key the block does not have is one this firmware does not know.
        if let (Some(old), Some(new)) = (s.environment.get(key), posted.get(key)) {
            parsed.push((key, parse_env(key, old, new).ok_or_else(bad_json)?));
        }
    }
    if parsed
        .iter()
        .any(|(k, v)| *k == "fan_external_timeout_s" && v.as_u64() > Some(86_400))
    {
        return Err(failed());
    }
    for (key, value) in parsed {
        if s.environment.get(key) == Some(&value) {
            continue;
        }
        if s.save_fail.as_deref() == Some(key) {
            return Err(failed());
        }
        s.environment.insert(key.to_owned(), value);
    }
    Ok(())
}

/// 400 in the `{status, error}` shape (fan, settings).
fn bad() -> Reply {
    js(400, json!({"status": "error", "error": "bad_request"}))
}

/// 400 in the `{status, message}` shape (users, restore).
fn bad_msg(message: &str) -> Reply {
    js(400, json!({"status": "error", "message": message}))
}

/// 400 in the `{success, message}` shape (login, tokens, certificates).
fn bad_success(message: &str) -> Reply {
    js(400, json!({"success": false, "message": message}))
}

/// The value of `key` in a `k=v&k=v` form body or query string.
fn form_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// Whether `new` has the same JSON shape as the known-good `old`.
fn fits(old: &Value, new: &Value) -> bool {
    match (old, new) {
        (Value::Number(o), Value::Number(n)) => !o.is_i64() || n.is_i64(),
        (Value::Array(o), Value::Array(n)) => o
            .first()
            .is_none_or(|first| n.iter().all(|x| fits(first, x))),
        (Value::Object(o), Value::Object(n)) => n
            .iter()
            .all(|(k, v)| o.get(k).is_some_and(|ov| fits(ov, v))),
        _ => std::mem::discriminant(old) == std::mem::discriminant(new),
    }
}

fn enum_ok(key: &str, v: &Value) -> bool {
    let allowed: &[&str] = match key {
        "ip_method" => &["dhcp", "static"],
        "ipv6_mode" => &["disabled", "slaac", "dhcpv6", "static"],
        _ => return true,
    };
    v.as_str().is_some_and(|s| allowed.contains(&s))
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

fn route(
    s: &mut State,
    method: &str,
    path: &str,
    query: &str,
    body: &str,
    raw: &[u8],
    ctype: &str,
) -> Reply {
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
                    "ds18b20_ext": {"temperature": 0.0, "valid": false, "present": false},
                    "rp2040": {"temperature": 36.3, "valid": true}},
                "fan": {"valid": s.fan_valid, "rpm": if s.fan_valid { 1200 } else { 0 },
                    "speed_percent": if s.fan_valid { duty } else { 0 }, "fault": false},
                "device": {"serial": "MOCK0000", "version": build(s), "board_revision": "mock", "hostname": "tank-mock"},
                "network": {"mac_address": "00:00:00:00:00:00", "ip_address": "192.168.1.100",
                    "subnet_mask": "255.255.255.0", "gateway": "192.168.1.1",
                    "ip_method": "DHCP", "ipv6_mode": "SLAAC", "ipv6_addresses": []},
                "power": {"state": power_state(s), "on_boot": false, "on_boot_delay": 0,
                    "follow_usb": false, "follow_usb_delay": 0},
                "beacon": s.beacon
            }),
        ),
        ("GET", "/api/device_info") if s.info_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/device_info") => js(
            200,
            json!({
                "serial": "MOCK0000", "version": build(s), "firmware_version": "1.0.0",
                "bootloader_version": 1, "board_revision": "mock",
                "ip_address": "192.168.1.100", "subnet_mask": "255.255.255.0",
                "gateway": "192.168.1.1", "mac_address": "00:00:00:00:00:00"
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
            // The firmware answers 200 with an empty body, valid request or not.
            if let Some(beacon) = json_body().and_then(|v| v["beacon"].as_bool()) {
                s.admin.push(Admin::Led { beacon });
                s.beacon = beacon;
            }
            Reply {
                code: 200,
                ctype: "text/plain",
                body: Vec::new(),
            }
        }
        ("GET", "/api/temp") if s.temp_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/temp") => {
            let (source, active) = active_probe(s);
            let header = s.header_temp.is_some();
            js(
                200,
                json!({
                    "status": "temp_reading",
                    "primary_source": s.environment.get("primary_temp_source"),
                    "active_source": source, "active_temperature": active,
                    "ds18b20": {"temperature": if s.onboard_valid { t } else { 0.0 },
                        "valid": s.onboard_valid, "unit": "celsius"},
                    "ds18b20_ext": {"temperature": s.header_temp.unwrap_or(0.0),
                        "valid": header, "present": header, "unit": "celsius"},
                    "rp2040": {"temperature": 36.3, "valid": true, "unit": "celsius"}
                }),
            )
        }
        ("GET", "/api/fan") if s.fan_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/fan") if !s.fan_valid => js(
            500,
            json!({"status": "fan_error", "error": "Failed to read fan controller"}),
        ),
        ("GET", "/api/fan") if s.opts.v1_0_0_rc => js(
            200,
            json!({
                "status": "fan_reading",
                "pwm": {"duty": u32::from(duty) * 255 / 100, "percent": duty},
                "fan": {"rpm": if s.tach_valid { 1200 } else { 0 }, "fault": !s.tach_valid},
                "initialized": true
            }),
        ),
        ("GET", "/api/fan") => js(
            200,
            json!({
                "status": "fan_reading",
                "pwm": {"duty": u32::from(duty) * 255 / 100, "percent": duty, "base_hz": 26000, "divide": 1, "effective_hz": 26000},
                "fan": {"rpm": if s.tach_valid { 1200 } else { 0 }, "tach_count": if s.tach_valid { 40 } else { 0 },
                    "tach_valid": s.tach_valid, "fault": !s.tach_valid, "stall": !s.tach_valid,
                    "spin_fail": false, "drive_fail": false, "watchdog": false, "status_reg": 0},
                "tach": {"pulses_per_rev": 2, "edges": 5, "edges_auto": true, "range": 1, "min_rpm": 500},
                "control": {"mode": control_mode(s), "target_percent": 40, "min_drive_percent": 0},
                "initialized": true
            }),
        ),
        ("POST", "/api/fan/set") if s.fan_set_fail.is_some() => js(
            s.fan_set_fail.unwrap_or(500),
            json!({"status": "fan_set_error", "error": "Failed to set fan speed"}),
        ),
        ("POST", "/api/fan/set") => {
            let pct = match (form_field(body, "duty"), form_field(body, "percent")) {
                (Some(d), _) => d
                    .parse::<u8>()
                    .ok()
                    .map(|d| (u16::from(d) * 100 / 255) as u8),
                (None, Some(p)) => p.parse::<u8>().ok(),
                _ => None,
            };
            let Some(pct) = pct else {
                return bad();
            };
            s.admin.push(Admin::FanSet { percent: pct });
            s.fan_set_at = Some(Instant::now());
            if external(s) {
                s.duty_percent = pct.min(100);
            }
            js(
                200,
                json!({"status": "fan_set_success",
                    "pwm": {"duty": u32::from(s.duty_percent) * 255 / 100, "percent": s.duty_percent},
                    "note": "automatic control may override this value"}),
            )
        }
        (_, "/api/fan/calibrate") if s.opts.v1_0_0_rc => js(404, json!({"status": "not_found"})),
        ("GET", "/api/fan/calibrate") if s.calibration_fail500 => {
            js(500, json!({"status": "error"}))
        }
        ("GET", "/api/fan/calibrate") => js(
            200,
            json!({
                "state": s.calibration, "phase": "none", "progress_percent": 0, "elapsed_ms": 0,
                "abort_reason": null,
                "result": {
                    "tach_present": true, "monotonic": true, "atx_power_on": true,
                    "budget_cutoff": false, "used_retry": false, "min_spin_percent": 15,
                    "max_rpm": 1490, "rpm_at": [[15, 380], [50, 820], [100, 1490]],
                    "chosen_pwm_base_hz": 26000, "chosen_edges": 5, "chosen_range": 1,
                    "assumed_ppr": 2, "suggested_ppr": 2, "confidence": 90,
                    "note": "calibration complete"
                }
            }),
        ),
        ("POST", "/api/fan/calibrate") => {
            let action = form_field(body, "action").unwrap_or("start");
            s.admin.push(Admin::FanCalibrate {
                action: action.to_owned(),
            });
            match form_field(body, "action") {
                Some("abort") => js(200, json!({"status": "calibration_abort_requested"})),
                Some("reset") => js(200, json!({"status": "fan_hw_reset"})),
                _ => js(202, json!({"status": "calibration_started"})),
            }
        }
        ("GET", "/api/settings") if s.settings_fail500 => js(500, json!({"status": "error"})),
        ("GET", "/api/settings") => {
            let mut all = s.other_settings.clone();
            all.insert("environment".into(), Value::Object(s.environment.clone()));
            js(200, Value::Object(all))
        }
        ("POST", "/api/settings") => {
            let Ok(Value::Object(posted)) = serde_json::from_str::<Value>(body) else {
                return js(400, json!({"status": "error", "error": "bad_json"}));
            };
            let mut before = std::mem::take(&mut s.before_post);
            s.environment.append(&mut before);
            let saved = match posted.get("environment") {
                Some(Value::Object(env)) => post_environment(s, env),
                _ => Ok(()),
            };
            let mut after = std::mem::take(&mut s.after_post);
            s.environment.append(&mut after.environment);
            s.settings_fail500 |= after.fail_settings;
            if let Some(state) = after.calibration {
                s.calibration = state;
            }
            if let Err(reply) = saved {
                return reply;
            }
            for (k, v) in posted {
                // Ignore unknown keys and values of the wrong type.
                if let (Value::Object(o), Some(Value::Object(group))) =
                    (v, s.other_settings.get_mut(&k))
                {
                    for (key, new) in o {
                        if group.get(&key).is_some_and(|old| fits(old, &new)) && enum_ok(&key, &new)
                        {
                            group.insert(key, new);
                        }
                    }
                }
            }
            js(
                200,
                json!({"status": "settings_updated", "result": "success"}),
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
            let label = json_body()
                .and_then(|v| text(&v, "label"))
                .unwrap_or_else(|| "token".to_owned());
            s.admin.push(Admin::TokenCreate { label });
            js(
                200,
                json!({"success": true, "id": "ee00ff11", "token": "ee00ff11.mocksecret"}),
            )
        }
        ("DELETE", "/api/tokens") => {
            let Some(id) = form_field(query, "id")
                .map(str::to_owned)
                .or_else(|| json_body().and_then(|v| text(&v, "id")))
            else {
                return bad_success("id required");
            };
            s.admin.push(Admin::TokenDelete { id });
            js(200, json!({"success": true}))
        }
        ("GET", "/api/users") => js(200, json!({"1": {"username": "admin"}})),
        ("POST", "/api/users") => {
            let Some(v) = json_body() else {
                return bad_msg("invalid JSON");
            };
            let (Some(action), Some(username)) = (text(&v, "action"), text(&v, "username")) else {
                return bad_msg("action and username required");
            };
            let password = text(&v, "password");
            let pw_ok = password
                .as_ref()
                .is_some_and(|p| (8..=64).contains(&p.len()));
            match action.as_str() {
                "create" if !(1..=31).contains(&username.len()) || !pw_ok => {
                    return bad_msg("invalid username or password length");
                }
                "update" if !pw_ok => return bad_msg("invalid password length"),
                "create" | "update" | "delete" => {}
                _ => return bad_msg("unknown action"),
            }
            s.admin.push(Admin::User {
                action,
                username,
                password,
            });
            js(200, json!({"status": "success", "message": "user updated"}))
        }
        ("POST", "/api/certificates/upload") => {
            let Some(boundary) = ctype.split_once("boundary=").map(|(_, b)| b) else {
                return bad_success("multipart body required");
            };
            let (Some(certificate), Some(private_key)) = (
                multipart_part(raw, boundary, "certificate"),
                multipart_part(raw, boundary, "private_key"),
            ) else {
                return bad_success("certificate and private_key required");
            };
            s.admin.push(Admin::Certificates {
                certificate,
                private_key,
            });
            js(
                200,
                json!({"success": true, "message": "certificates stored"}),
            )
        }
        ("POST", "/api/login") => {
            let creds =
                json_body().and_then(|v| Some((text(&v, "username")?, text(&v, "password")?)));
            match creds {
                Some((u, p)) if !u.is_empty() && !p.is_empty() => js(200, json!({"success": true})),
                _ => bad_success("username and password required"),
            }
        }
        ("POST", "/api/logout") => js(200, json!({"success": true})),
        ("POST", "/api/reset/config") => {
            js(200, json!({"status": "reset_config", "result": "accepted"}))
        }
        ("POST", "/api/reset/device") => {
            js(200, json!({"status": "reset_device", "result": "accepted"}))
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

/// Both builds call themselves 1.0.0; only the commit tells them apart.
fn build(s: &State) -> &'static str {
    if s.opts.v1_0_0_rc {
        "1.0.0 (9091a1e)"
    } else {
        "1.0.0 (abc1234)"
    }
}

fn power_state(s: &State) -> String {
    s.power_state
        .clone()
        .unwrap_or_else(|| if s.powered { "on" } else { "off" }.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(m: &Mock, env: Value) -> u16 {
        let body = json!({"environment": env}).to_string();
        let mut s = TcpStream::connect(m.addr).unwrap();
        write!(
            s,
            "POST /api/settings HTTP/1.1\r\nAuthorization: Bearer t\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).unwrap();
        reply[9..12].parse().unwrap()
    }

    #[test]
    fn a_settings_post_merges() {
        let m = Mock::start("t").unwrap();
        m.set_env("from_newer_firmware", Some(json!(1)));
        let mut want = m.environment();
        let sent = json!({"fan_hysteresis_percent": 7, "fan_cal_min_spin_percent": 0,
            "fan_cal_max_rpm": 0, "not_a_setting": 1});
        assert_eq!(post(&m, sent), 200);
        want.insert("fan_hysteresis_percent".into(), json!(7));
        assert_eq!(m.environment(), want);
        // A short curve overwrites by position, and a percent wraps at 256.
        let short = json!({"fan_curve": [{"temperature": 21.04, "fan_percent": 300}]});
        assert_eq!(post(&m, short), 200);
        want["fan_curve"][0] = json!({"temperature": 21.0, "fan_percent": 44});
        assert_eq!(m.environment(), want);
    }

    #[test]
    fn a_body_the_firmware_cannot_parse_or_save_changes_nothing() {
        let m = Mock::start("t").unwrap();
        let want = m.environment();
        for (env, code) in [
            (
                json!({"fan_hysteresis_percent": 7, "primary_temp_source": "1"}),
                400,
            ),
            (json!({"fan_curve": [{"fan_percent": 30.5}]}), 400),
            (
                json!({"fan_hysteresis_percent": 7, "fan_external_timeout_s": 86401}),
                500,
            ),
        ] {
            assert_eq!(post(&m, env), code);
            assert_eq!(m.environment(), want);
        }
    }

    #[test]
    fn older_firmware_ignores_the_external_timeout() {
        let opts = Options {
            no_external_timeout: true,
            ..Options::default()
        };
        let m = Mock::start_with("t", opts).unwrap();
        assert_eq!(post(&m, json!({"fan_external_timeout_s": 60})), 200);
        assert!(!m.environment().contains_key("fan_external_timeout_s"));
    }
}
