//! Typed Tank API client. Bearer token only, never cookies.
//!
//! Types are lenient on unknown fields (serde ignores them) and strict on the
//! fields tankard reads. M0 wires `GET /api/status`; the rest of api.md lands
//! in v0.1.

use serde::Deserialize;
use std::time::Duration;

#[derive(Debug)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Status {
    /// Milliseconds since the board booted.
    pub uptime: u64,
    pub temperature: StatusTemp,
    pub fan: StatusFan,
    pub power: StatusPower,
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
    pub state: String,
}

pub struct Client {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl Client {
    /// `insecure_http` must be true to talk plain HTTP. Certificate pinning
    /// lands in v0.1; a pin is refused here rather than silently ignored.
    pub fn new(
        base: &str,
        token: &str,
        insecure_http: bool,
        pin_sha256: Option<&str>,
    ) -> Result<Client, Error> {
        if base.starts_with("http://") && !insecure_http {
            return Err(Error("plain http needs tls.insecure_http = true".into()));
        }
        if pin_sha256.is_some() {
            return Err(Error("tls.pin_sha256 is not implemented yet".into()));
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into();
        Ok(Client {
            base: base.trim_end_matches('/').to_owned(),
            token: token.trim().to_owned(),
            agent,
        })
    }

    fn get(&self, path: &str) -> Result<String, Error> {
        let mut resp = self
            .agent
            .get(format!("{}{path}", self.base))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|e| Error(format!("GET {path}: {e}")))?;
        resp.body_mut()
            .read_to_string()
            .map_err(|e| Error(format!("GET {path}: {e}")))
    }

    pub fn status(&self) -> Result<Status, Error> {
        let body = self.get("/api/status")?;
        serde_json::from_str(&body).map_err(|e| Error(format!("GET /api/status: {e}")))
    }
}
