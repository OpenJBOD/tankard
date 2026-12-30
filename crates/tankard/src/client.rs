//! Typed Tank API client. Bearer token only, no cookies. Types ignore unknown
//! fields. A settings write names only the keys it changes; the board keeps the rest.

use crate::board_fan::BoardFan;
use crate::config::TlsSection;
use crate::pin::{Pin, PinConnector};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::io::Read;
use std::time::Duration;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};

#[derive(Debug)]
pub struct Error {
    pub text: String,
    /// HTTP status, when the board answered with an error.
    pub status: Option<u16>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for Error {}

type Res<T> = Result<T, Error>;

fn err(text: String) -> Error {
    Error { text, status: None }
}

/// The board's own words from an error reply, bounded and on one line.
fn board_text(resp: &mut ureq::http::Response<ureq::Body>) -> String {
    let mut raw = Vec::new();
    let _ = resp.body_mut().as_reader().take(512).read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let said = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
        ["error", "message"]
            .iter()
            .find_map(|k| v[*k].as_str().map(str::to_owned))
    });
    one_line(&said.unwrap_or(text))
}

/// Foreign text for a terminal or a log line: at most 200 characters, no control characters.
pub(crate) fn one_line(text: &str) -> String {
    text.chars()
        .take(200)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// A board string that gets printed.
fn clean<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    String::deserialize(d).map(|s| one_line(&s))
}

/// For one try of a request. A read gets two tries, a write one.
pub const FAST: Duration = Duration::from_secs(10);
const SLOW: Duration = Duration::from_secs(120);

#[derive(Debug, Deserialize, PartialEq)]
pub struct Status {
    pub uptime: u64,
    pub temperature: StatusTemp,
    pub fan: StatusFan,
    pub power: StatusPower,
    pub beacon: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct StatusTemp {
    pub valid: bool,
    pub active_source: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct StatusFan {
    pub valid: bool,
    pub rpm: u32,
    pub speed_percent: u8,
    pub fault: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct StatusPower {
    #[serde(deserialize_with = "clean")]
    pub state: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct DeviceInfo {
    pub serial: String,
    /// Build string: the version and the git commit.
    pub version: String,
    pub firmware_version: String,
    pub board_revision: String,
}

/// GET /api/power body: `{"status":"power_status","state":"on"|"off"}`.
/// Any other state, or a missing one, is a parse error, never "off".
#[derive(Debug, Deserialize, PartialEq)]
#[serde(try_from = "RawPower")]
pub struct PowerState {
    pub powered_on: bool,
}

#[derive(Deserialize)]
struct RawPower {
    state: String,
}

impl TryFrom<RawPower> for PowerState {
    type Error = String;
    fn try_from(r: RawPower) -> Result<Self, String> {
        match r.state.as_str() {
            "on" => Ok(Self { powered_on: true }),
            "off" => Ok(Self { powered_on: false }),
            o => Err(format!("unknown power state {o:?}")),
        }
    }
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct PowerReply {
    pub status: String,
    pub result: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Sensor {
    pub temperature: f64,
    pub valid: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Temp {
    #[serde(deserialize_with = "clean")]
    pub active_source: String,
    pub active_temperature: f64,
    pub ds18b20: Sensor,
    pub ds18b20_ext: Option<Sensor>,
    pub rp2040: Option<Sensor>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Fan {
    pub pwm: FanPwm,
    pub fan: FanTach,
    /// Absent on v1.0.0-rc, like `tach_valid`.
    pub control: Option<FanControl>,
    pub initialized: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct FanPwm {
    pub percent: u8,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct FanTach {
    pub rpm: u32,
    pub tach_valid: Option<bool>,
    pub fault: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct FanControl {
    #[serde(deserialize_with = "clean")]
    pub mode: String,
    pub target_percent: u8,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Calibration {
    #[serde(deserialize_with = "clean")]
    pub state: String,
    pub progress_percent: u8,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct StatusReply {
    pub status: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct TokenMeta {
    pub id: String,
    pub label: String,
}

#[derive(Deserialize)]
pub struct NewToken {
    pub id: String,
    pub token: String,
}

impl std::fmt::Debug for NewToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NewToken {{ id: {:?}, token: <redacted> }}", self.id)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CurvePoint {
    pub temperature: f64,
    pub fan_percent: u8,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Environment {
    pub use_external_fan_control: bool,
    pub fan_curve: Vec<CurvePoint>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Settings {
    pub environment: Environment,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// Every settings write there is. No other key and no other block can be sent.
#[derive(Debug, Clone, PartialEq)]
pub enum EnvironmentPatch {
    Fan(BoardFan),
    /// `use_external_fan_control = false`; there is no way to turn it on.
    ExternalOff,
}

impl Environment {
    pub fn curve_points(&self) -> Vec<(f64, f64)> {
        let mut p: Vec<_> = self
            .fan_curve
            .iter()
            .map(|c| (c.temperature, f64::from(c.fan_percent)))
            .collect();
        p.sort_by(|a, b| a.0.total_cmp(&b.0));
        p
    }
}

pub struct Client {
    base: String,
    token: String,
    fast: ureq::Agent,
    slow: ureq::Agent,
}

/// Never prints the token.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Client {{ base: {:?}, token: <redacted> }}", self.base)
    }
}

fn agent(t: Duration, pin: Option<Pin>) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(t))
        .proxy(None)
        .http_status_as_error(false)
        .build();
    match pin {
        None => config.into(),
        Some(pin) => ureq::Agent::with_parts(
            config,
            TcpConnector::default().chain(PinConnector::new(pin)),
            DefaultResolver::default(),
        ),
    }
}

/// True when the board closed the connection instead of answering.
fn dropped(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    matches!(e, ureq::Error::Io(e) if matches!(
        e.kind(),
        BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof
    ))
}

impl Client {
    /// https needs a pin and trusts only that key; http needs `insecure_http`.
    pub fn new(base: &str, token: &str, tls: &TlsSection) -> Res<Client> {
        let pin = tls.check(base).map_err(|e| err(e.0))?;
        Ok(Client {
            base: base.trim_end_matches('/').to_owned(),
            token: token.trim().to_owned(),
            fast: agent(FAST, pin),
            slow: agent(SLOW, pin),
        })
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn check(
        path: &str,
        r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Res<ureq::http::Response<ureq::Body>> {
        let mut resp = r.map_err(|e| err(format!("{path}: {e}")))?;
        let code = resp.status().as_u16();
        let why = match code {
            ..=399 => return Ok(resp),
            401 => "token rejected, or firmware older than 1.0".to_owned(),
            _ => board_text(&mut resp),
        };
        Err(Error {
            text: format!("{path}: HTTP {code}: {why}"),
            status: Some(code),
        })
    }

    fn done(path: &str, r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Res<String> {
        Self::check(path, r)?
            .body_mut()
            .read_to_string()
            .map_err(|e| err(format!("{path}: {e}")))
    }

    /// A dropped connection is tried once more, so one read can take 20 s. The board closes a connection
    /// after 10 s without a request, which can cross with the next poll.
    fn get(&self, path: &str) -> Res<String> {
        let call = || {
            self.fast
                .get(format!("{}{path}", self.base))
                .header("Authorization", self.auth())
                .call()
        };
        let r = match call() {
            Err(e) if dropped(&e) => call(),
            r => r,
        };
        Self::done(&format!("GET {path}"), r)
    }

    fn post(&self, path: &str, ctype: &str, body: &[u8], slow: bool) -> Res<String> {
        let a = if slow { &self.slow } else { &self.fast };
        let r = a
            .post(format!("{}{path}", self.base))
            .header("Authorization", self.auth())
            .header("Content-Type", ctype)
            .send(body);
        Self::done(&format!("POST {path}"), r)
    }

    fn get_json<T: for<'a> Deserialize<'a>>(&self, path: &str) -> Res<T> {
        let body = self.get(path)?;
        serde_json::from_str(&body).map_err(|e| err(format!("GET {path}: {e}")))
    }

    fn post_json<T: for<'a> Deserialize<'a>>(&self, path: &str, body: &Value) -> Res<T> {
        let text = self.post(path, "application/json", body.to_string().as_bytes(), false)?;
        serde_json::from_str(&text).map_err(|e| err(format!("POST {path}: {e}")))
    }

    fn post_form<T: for<'a> Deserialize<'a>>(&self, path: &str, form: &str) -> Res<T> {
        let text = self.post(
            path,
            "application/x-www-form-urlencoded",
            form.as_bytes(),
            false,
        )?;
        serde_json::from_str(&text).map_err(|e| err(format!("POST {path}: {e}")))
    }

    pub fn status(&self) -> Res<Status> {
        self.get_json("/api/status")
    }
    pub fn device_info(&self) -> Res<DeviceInfo> {
        self.get_json("/api/device_info")
    }
    pub fn power(&self) -> Res<PowerState> {
        self.get_json("/api/power")
    }
    pub fn temp(&self) -> Res<Temp> {
        self.get_json("/api/temp")
    }
    pub fn fan(&self) -> Res<Fan> {
        self.get_json("/api/fan")
    }
    pub fn calibration(&self) -> Res<Calibration> {
        self.get_json("/api/fan/calibrate")
    }
    pub fn settings(&self) -> Res<Settings> {
        self.get_json("/api/settings")
    }
    /// The `environment` block as the board sends it, whatever its keys.
    pub fn environment(&self) -> Res<Map<String, Value>> {
        #[derive(Deserialize)]
        struct Raw {
            environment: Map<String, Value>,
        }
        self.get_json("/api/settings").map(|r: Raw| r.environment)
    }
    pub fn tokens(&self) -> Res<Vec<TokenMeta>> {
        self.get_json("/api/tokens")
    }
    pub fn settings_backup(&self) -> Res<Vec<u8>> {
        let path = "/api/settings/backup";
        let r = self
            .fast
            .get(format!("{}{path}", self.base))
            .header("Authorization", self.auth())
            .call();
        Self::check(&format!("GET {path}"), r)?
            .body_mut()
            .read_to_vec()
            .map_err(|e| err(format!("GET {path}: {e}")))
    }

    // Writes. Power always uses POST, which the board accepts.

    pub fn set_power(&self, on: bool) -> Res<PowerReply> {
        let p = if on {
            "/api/power/on"
        } else {
            "/api/power/off"
        };
        let text = self.post(p, "application/json", b"", false)?;
        serde_json::from_str(&text).map_err(|e| err(format!("POST {p}: {e}")))
    }
    pub fn set_beacon(&self, on: bool) -> Res<()> {
        self.post(
            "/api/led",
            "application/json",
            serde_json::json!({ "beacon": on }).to_string().as_bytes(),
            false,
        )
        .map(|_| ())
    }
    pub fn fan_set(&self, percent: u8) -> Res<StatusReply> {
        self.post_form("/api/fan/set", &format!("percent={percent}"))
    }
    pub fn fan_calibrate(&self, action: &str) -> Res<StatusReply> {
        self.post_form("/api/fan/calibrate", &format!("action={action}"))
    }
    /// One POST, never retried. The board keeps every key that is not sent.
    ///
    /// The `compile_fail` tests on [`Reader`] and [`FanWriter`] are this call on the other types:
    ///
    /// ```no_run
    /// let c = tankard::client::Client::new("http://x", "t", &tankard::config::TlsSection::http()).unwrap();
    /// c.patch_environment(&tankard::client::EnvironmentPatch::ExternalOff);
    /// ```
    pub fn patch_environment(&self, patch: &EnvironmentPatch) -> Res<()> {
        let env = match patch {
            EnvironmentPatch::Fan(fan) => Value::Object(fan.declared()),
            EnvironmentPatch::ExternalOff => {
                serde_json::json!({ "use_external_fan_control": false })
            }
        };
        self.post_json::<StatusReply>("/api/settings", &serde_json::json!({ "environment": env }))
            .map(|_| ())
    }
    pub fn create_token(&self, label: &str) -> Res<NewToken> {
        self.post_json("/api/tokens", &serde_json::json!({ "label": label }))
    }
    pub fn delete_token(&self, id: &str) -> Res<()> {
        let path = "/api/tokens";
        let r = self
            .fast
            .delete(format!("{}{path}", self.base))
            .header("Authorization", self.auth())
            .header("Content-Type", "application/json")
            .force_send_body()
            .send(serde_json::json!({ "id": id }).to_string().as_bytes());
        Self::done("DELETE /api/tokens", r).map(|_| ())
    }
    pub fn user_action(&self, action: &str, username: &str, password: Option<&str>) -> Res<()> {
        let mut b = serde_json::json!({ "action": action, "username": username });
        if let Some(p) = password {
            b["password"] = Value::String(p.to_owned());
        }
        self.post(
            "/api/users",
            "application/json",
            b.to_string().as_bytes(),
            false,
        )
        .map(|_| ())
    }
    pub fn settings_restore(&self, settings_dat: &[u8]) -> Res<()> {
        self.post(
            "/api/settings/restore",
            "application/octet-stream",
            settings_dat,
            true,
        )
        .map(|_| ())
    }
    pub fn firmware_upload(&self, image: &[u8]) -> Res<()> {
        self.post("/api/firmware", "application/octet-stream", image, true)
            .map(|_| ())
    }
    pub fn certificates_upload(&self, cert_der: &[u8], key_der: &[u8]) -> Res<()> {
        let b = "tankard-form-boundary";
        let mut body = Vec::new();
        for (name, data) in [("certificate", cert_der), ("private_key", key_der)] {
            body.extend_from_slice(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{name}.der\"\r\nContent-Type: application/octet-stream\r\n\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{b}--\r\n").as_bytes());
        self.post(
            "/api/certificates/upload",
            &format!("multipart/form-data; boundary={b}"),
            &body,
            false,
        )
        .map(|_| ())
    }

    /// Idempotent, confirmed by reading back; true when it changed something.
    pub fn fan_release(&self) -> Res<bool> {
        if !self.settings()?.environment.use_external_fan_control {
            return Ok(false);
        }
        self.patch_environment(&EnvironmentPatch::ExternalOff)?;
        if self.settings()?.environment.use_external_fan_control {
            return Err(err("fan release did not take effect".into()));
        }
        Ok(true)
    }
}

/// Read-only view of the board. The daemon holds this, so a write call there fails to compile.
///
/// ```compile_fail,E0599
/// let r = tankard::client::Reader::new("http://x", "t", &tankard::config::TlsSection::http()).unwrap();
/// r.set_power(true);
/// ```
///
/// ```compile_fail,E0599
/// let r = tankard::client::Reader::new("http://x", "t", &tankard::config::TlsSection::http()).unwrap();
/// r.patch_environment(&tankard::client::EnvironmentPatch::ExternalOff);
/// ```
pub struct Reader(Client);

impl Reader {
    pub fn new(base: &str, token: &str, tls: &TlsSection) -> Res<Reader> {
        Client::new(base, token, tls).map(Reader)
    }

    pub fn status(&self) -> Res<Status> {
        self.0.status()
    }

    pub fn device_info(&self) -> Res<DeviceInfo> {
        self.0.device_info()
    }

    pub fn temp(&self) -> Res<Temp> {
        self.0.temp()
    }

    pub fn settings(&self) -> Res<Settings> {
        self.0.settings()
    }

    pub fn fan(&self) -> Res<Fan> {
        self.0.fan()
    }

    pub fn calibration(&self) -> Res<Calibration> {
        self.0.calibration()
    }
}

/// The daemon's only write path, used in drive mode: `fan_set` and nothing else.
///
/// ```compile_fail,E0599
/// let w = tankard::client::FanWriter::new("http://x", "t", &tankard::config::TlsSection::http()).unwrap();
/// w.set_power(true);
/// ```
///
/// ```compile_fail,E0599
/// let w = tankard::client::FanWriter::new("http://x", "t", &tankard::config::TlsSection::http()).unwrap();
/// w.patch_environment(&tankard::client::EnvironmentPatch::ExternalOff);
/// ```
pub struct FanWriter(Client);

impl FanWriter {
    pub fn new(base: &str, token: &str, tls: &TlsSection) -> Res<FanWriter> {
        Client::new(base, token, tls).map(FanWriter)
    }

    /// Ok only when the board says it took the value.
    pub fn fan_set(&self, percent: u8) -> Res<()> {
        let status = self.0.fan_set(percent)?.status;
        if status != "fan_set_success" {
            return Err(err(format!(
                "POST /api/fan/set: status {:?}",
                one_line(&status)
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod power_tests {
    use super::PowerState;

    fn parse(s: &str) -> Result<PowerState, serde_json::Error> {
        serde_json::from_str(s)
    }

    #[test]
    fn firmware_bytes_parse() {
        let off = parse(r#"{"status":"power_status","state":"off"}"#).unwrap();
        assert!(!off.powered_on);
        let on = parse(r#"{"status":"power_status","state":"on"}"#).unwrap();
        assert!(on.powered_on);
    }

    #[test]
    fn unknown_or_missing_state_is_an_error() {
        assert!(parse(r#"{"state":"unknown"}"#).is_err());
        assert!(parse(r#"{"powered_on":true}"#).is_err());
    }
}
