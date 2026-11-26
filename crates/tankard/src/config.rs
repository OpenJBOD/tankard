//! Per-instance TOML config: `/etc/tankard/<name>.toml`, or `-c <path>`.
//!
//! Keys that guard hardware or data are required: an absent key is an error,
//! never a silent default. Unknown keys are errors too, so typos surface.

use serde::Deserialize;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tank: TankSection,
    pub tls: TlsSection,
    pub metrics: MetricsSection,
    pub power: PowerSection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TankSection {
    /// Board base URL, for example `https://192.0.2.10`. Host must be an IP literal.
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsSection {
    /// SPKI sha256 pin (hex). Enforced from v0.1; accepted and validated now.
    pub pin_sha256: Option<String>,
    /// Plain HTTP needs this set to true, explicitly.
    pub insecure_http: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSection {
    /// Directory the textfile collector reads. The file is `tankard-<name>.prom`.
    pub dir: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerSection {
    /// argv run before any power-off. Exit 0 within `guard_timeout_secs` allows it.
    pub off_guard: Vec<String>,
    pub guard_timeout_secs: u64,
}

#[derive(Debug)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ConfigError {}

/// A tank instance name: `[a-z0-9][a-z0-9_-]*`, so it is safe in a unit
/// instance, a file name and a metric label value.
pub fn valid_name(name: &str) -> bool {
    let mut c = name.chars();
    matches!(c.next(), Some(f) if f.is_ascii_lowercase() || f.is_ascii_digit())
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// Default config path for an instance name.
pub fn default_path(name: &str) -> PathBuf {
    PathBuf::from(format!("/etc/tankard/{name}.toml"))
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let cfg: Config = toml::from_str(text).map_err(|e| ConfigError(format!("config: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("config {}: {e}", path.display())))?;
        Config::parse(&text)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let https = self.tank.url.starts_with("https://");
        if !https && !(self.tank.url.starts_with("http://") && self.tls.insecure_http) {
            return Err(ConfigError(
                "tank.url must be https://, or http:// with tls.insecure_http = true".into(),
            ));
        }
        if let Some(p) = &self.tls.pin_sha256
            && !(p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(ConfigError(
                "tls.pin_sha256 must be 64 hex characters".into(),
            ));
        }
        if self.power.off_guard.is_empty() || self.power.off_guard[0].is_empty() {
            return Err(ConfigError(
                "power.off_guard must be a non-empty argv array".into(),
            ));
        }
        if self.power.guard_timeout_secs == 0 {
            return Err(ConfigError(
                "power.guard_timeout_secs must be greater than 0".into(),
            ));
        }
        self.board_ip().map(|_| ())
    }

    /// The board's IP, taken from `tank.url`. systemd's `IPAddressAllow=` takes
    /// addresses, not names, so the URL host must be an IP literal.
    pub fn board_ip(&self) -> Result<IpAddr, ConfigError> {
        let rest = self.tank.url.split_once("://").map_or("", |(_, r)| r);
        let authority = rest.split(['/', '?']).next().unwrap_or("");
        let host = if let Some(v6) = authority.strip_prefix('[') {
            v6.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        host.parse().map_err(|_| {
            ConfigError(format!(
                "tank.url host {host:?} must be an IP literal (IPAddressAllow takes no names)"
            ))
        })
    }

    /// The systemd drop-in the host installs as
    /// `/etc/systemd/system/tankard@<name>.service.d/host.conf`.
    pub fn dropin(&self) -> String {
        format!(
            "[Service]\nIPAddressAllow={}\nReadWritePaths={}\n",
            self.board_ip().map(|i| i.to_string()).unwrap_or_default(),
            self.metrics.dir.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const GOOD: &str = r#"
[tank]
url = "https://192.0.2.10"
[tls]
insecure_http = false
[metrics]
dir = "/var/lib/metrics"
[power]
off_guard = ["/bin/true"]
guard_timeout_secs = 30
"#;

    #[test]
    fn parses_and_renders_dropin() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(
            c.dropin(),
            "[Service]\nIPAddressAllow=192.0.2.10\nReadWritePaths=/var/lib/metrics\n"
        );
    }

    #[test]
    fn absent_guard_is_an_error() {
        let bad = GOOD.replace("off_guard = [\"/bin/true\"]\n", "");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn http_needs_explicit_opt_in() {
        let bad = GOOD.replace("https://", "http://");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn hostname_is_rejected() {
        let bad = GOOD.replace("192.0.2.10", "tank.example");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn names() {
        assert!(valid_name("tank-1") && valid_name("a"));
        assert!(!valid_name("") && !valid_name("-a") && !valid_name("A") && !valid_name("a b"));
    }
}
