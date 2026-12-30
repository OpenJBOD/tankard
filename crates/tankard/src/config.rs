//! Per-instance TOML config. Keys that guard hardware or data are required;
//! unknown keys are errors.

use crate::board_fan::BoardFan;
use serde::Deserialize;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tank: TankSection,
    #[serde(default)]
    pub tls: TlsSection,
    #[serde(default)]
    pub metrics: MetricsSection,
    #[serde(default)]
    pub power: PowerSection,
    pub smart: SmartSection,
    pub fan: FanSection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TankSection {
    /// Board base URL, for example `https://192.0.2.10`. Host must be an IP literal.
    pub url: String,
    /// Settings stored on the board. Only `fan apply` writes them.
    #[serde(default)]
    pub environment: BoardFan,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsSection {
    #[serde(default)]
    pub insecure_http: bool,
    /// `sha256//<base64 SHA-256 of the DER SubjectPublicKeyInfo>`, as curl's `--pinnedpubkey`.
    pub pin_sha256: Option<String>,
}

impl TlsSection {
    /// Plain HTTP, for tests and loopback mocks.
    pub fn http() -> TlsSection {
        TlsSection {
            insecure_http: true,
            pin_sha256: None,
        }
    }

    /// Checks the scheme against the pin rules; returns the parsed pin for https.
    pub fn check(&self, url: &str) -> Result<Option<crate::pin::Pin>, ConfigError> {
        if url.starts_with("https://") {
            let Some(p) = &self.pin_sha256 else {
                return Err(ConfigError(
                    "an https:// tank.url requires tls.pin_sha256".into(),
                ));
            };
            let pin = crate::pin::Pin::parse(p)
                .map_err(|e| ConfigError(format!("tls.pin_sha256: {e}")))?;
            Ok(Some(pin))
        } else if url.starts_with("http://") {
            if !self.insecure_http {
                return Err(ConfigError(
                    "tank.url must be https://, or http:// with tls.insecure_http = true".into(),
                ));
            }
            if self.pin_sha256.is_some() {
                return Err(ConfigError(
                    "tls.pin_sha256 needs an https:// tank.url".into(),
                ));
            }
            Ok(None)
        } else {
            Err(ConfigError(
                "tank.url must be https://, or http:// with tls.insecure_http = true".into(),
            ))
        }
    }
}

/// At least one of `listen` and `dir` is set.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSection {
    /// Serves `GET /metrics`, for example on `127.0.0.1:10070`.
    pub listen: Option<SocketAddr>,
    #[serde(default)]
    pub listen_beyond_loopback: bool,
    /// Textfile collector directory.
    pub dir: Option<PathBuf>,
}

impl MetricsSection {
    fn check(&self) -> Result<(), ConfigError> {
        let e = match self.listen {
            None if self.listen_beyond_loopback => {
                "metrics.listen_beyond_loopback needs metrics.listen".into()
            }
            None if self.dir.is_none() => "set metrics.listen or metrics.dir, or both".into(),
            Some(a) if !a.ip().is_loopback() && !self.listen_beyond_loopback => format!(
                "metrics.listen {a} is not a loopback address; \
                 that needs metrics.listen_beyond_loopback = true"
            ),
            _ => return Ok(()),
        };
        Err(ConfigError(e))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerSection {
    /// Absent means `power off` is always refused.
    pub off_guard: Option<Vec<String>>,
    #[serde(default = "default_guard_timeout")]
    pub guard_timeout_secs: u64,
}

impl Default for PowerSection {
    fn default() -> Self {
        PowerSection {
            off_guard: None,
            guard_timeout_secs: default_guard_timeout(),
        }
    }
}

fn default_guard_timeout() -> u64 {
    30
}
fn default_smartctl() -> String {
    "/usr/sbin/smartctl".into()
}
fn default_smart_timeout() -> u64 {
    15
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmartSection {
    /// Absolute path of smartctl (a unit has no useful PATH).
    #[serde(default = "default_smartctl")]
    pub smartctl: String,
    /// Patterns for whole drives, for example `/dev/disk/by-id/ata-*`. Only the
    /// last path component may use `*` and `?`.
    pub devices: Vec<String>,
    #[serde(default = "default_smart_timeout")]
    pub timeout_secs: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FanMode {
    /// Compute and export the target, never write it.
    #[default]
    Shadow,
    /// Send the target to the board while the board can time it out.
    Drive,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanSection {
    #[serde(default)]
    pub mode: FanMode,
    pub curve: Vec<[f64; 2]>,
    pub min_percent: u8,
    pub hysteresis_c: f64,
    pub max_drop_percent: u8,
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
        self.tls.check(&self.tank.url)?;
        self.tank
            .environment
            .check()
            .map_err(|e| ConfigError(format!("tank.environment: {e}")))?;
        self.metrics.check()?;
        if let Some(g) = &self.power.off_guard {
            if g.is_empty() || g[0].is_empty() {
                return Err(ConfigError(
                    "power.off_guard must be a non-empty argv array".into(),
                ));
            }
            if !std::path::Path::new(&g[0]).is_absolute() {
                return Err(ConfigError(
                    "power.off_guard[0] must be an absolute path (no PATH lookup)".into(),
                ));
            }
        }
        if self.power.guard_timeout_secs == 0 {
            return Err(ConfigError(
                "power.guard_timeout_secs must be greater than 0".into(),
            ));
        }
        self.fan_curve().map_err(ConfigError)?;
        if self.fan.curve.last().is_some_and(|p| p[1] < 100.0) {
            return Err(ConfigError("fan.curve must end at 100 percent".into()));
        }
        if self.fan.max_drop_percent == 0 {
            return Err(ConfigError(
                "fan.max_drop_percent must be 1 or more, or the fan never slows down".into(),
            ));
        }
        if self.fan.min_percent > 100
            || !self.fan.hysteresis_c.is_finite()
            || self.fan.hysteresis_c < 0.0
        {
            return Err(ConfigError(
                "fan.min_percent or fan.hysteresis_c out of range".into(),
            ));
        }
        if self.smart.devices.is_empty() {
            return Err(ConfigError("smart.devices must be non-empty".into()));
        }
        if !(1..=30).contains(&self.smart.timeout_secs) {
            return Err(ConfigError("smart.timeout_secs must be 1 to 30".into()));
        }
        if !self.smart.smartctl.starts_with('/') {
            return Err(ConfigError(
                "smart.smartctl must be an absolute path".into(),
            ));
        }
        self.board_ip().map(|_| ())
    }

    /// Things that load but will not work on this host as it is now.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        match self.power.off_guard.as_deref() {
            None => w.push("power.off_guard is not set, so `power off` is always refused".into()),
            Some([guard, ..]) if !Path::new(guard).is_file() => w.push(format!(
                "power.off_guard {guard} is not a file, so `power off` is refused"
            )),
            Some(_) => {}
        }
        if !Path::new(&self.smart.smartctl).is_file() {
            w.push(format!(
                "smart.smartctl {} is not a file",
                self.smart.smartctl
            ));
        }
        if let Some(dir) = self.metrics.dir.as_ref().filter(|d| !d.is_dir()) {
            w.push(format!("metrics.dir {} is not a directory", dir.display()));
        }
        if let Some(a) = self.metrics.listen.filter(|a| !a.ip().is_loopback()) {
            w.push(format!(
                "metrics.listen {a} is not loopback, so the systemd drop-in needs an \
                 IPAddressAllow= line for each scraper's address, localhost included"
            ));
        }
        for d in &self.smart.devices {
            if crate::smart::expand(d).is_empty() {
                w.push(format!("smart.devices {d} matches no drive"));
            }
        }
        w
    }

    pub fn fan_curve(&self) -> Result<crate::fan::Curve, String> {
        crate::fan::Curve::new(self.fan.curve.iter().map(|p| (p[0], p[1])).collect())
    }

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

    pub fn dropin(&self) -> String {
        let mut s = format!(
            "[Service]\nIPAddressAllow={}\n",
            self.board_ip().map(|i| i.to_string()).unwrap_or_default()
        );
        if self.metrics.listen.is_some_and(|a| a.ip().is_loopback()) {
            s.push_str("IPAddressAllow=localhost\n");
        }
        if let Some(dir) = &self.metrics.dir {
            s.push_str(&format!("ReadWritePaths={}\n", dir.display()));
        }
        s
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
pin_sha256 = "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
[metrics]
dir = "/var/lib/metrics"
[power]
off_guard = ["/bin/true"]
guard_timeout_secs = 30
[smart]
smartctl = "/usr/sbin/smartctl"
devices = ["/dev/disk/by-id/ata-*"]
timeout_secs = 15
[fan]
curve = [[30.0, 20.0], [40.0, 40.0], [50.0, 100.0]]
min_percent = 20
hysteresis_c = 2.0
max_drop_percent = 5
"#;

    #[test]
    fn parses_and_renders_dropin() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(
            c.dropin(),
            "[Service]\nIPAddressAllow=192.0.2.10\nReadWritePaths=/var/lib/metrics\n"
        );
    }

    const DIR: &str = "dir = \"/var/lib/metrics\"\n";

    /// GOOD with these lines as the whole [metrics] section.
    fn metrics(lines: &str) -> String {
        GOOD.replace(DIR, lines)
    }

    #[test]
    fn dropin_follows_the_metrics_outputs() {
        let dropin = |lines: &str| Config::parse(&metrics(lines)).unwrap().dropin();
        let board = "[Service]\nIPAddressAllow=192.0.2.10\n";
        let local = "IPAddressAllow=localhost\n";
        let rw = "ReadWritePaths=/var/lib/metrics\n";
        let v4 = "listen = \"127.0.0.1:10070\"\n";
        let v6 = "listen = \"[::1]:10070\"\n";
        let lan = "listen = \"192.0.2.20:10070\"\nlisten_beyond_loopback = true\n";
        assert_eq!(dropin(DIR), format!("{board}{rw}"));
        assert_eq!(dropin(v4), format!("{board}{local}"));
        assert_eq!(dropin(v6), format!("{board}{local}"));
        assert_eq!(dropin(&format!("{v4}{DIR}")), format!("{board}{local}{rw}"));
        assert_eq!(dropin(lan), board);
        assert_eq!(dropin(&format!("{lan}{DIR}")), format!("{board}{rw}"));
    }

    #[test]
    fn metrics_need_an_output() {
        for text in [
            metrics(""),
            GOOD.replace("[metrics]\n", "").replace(DIR, ""),
        ] {
            let e = err(&text);
            assert!(
                e.contains("metrics.listen") && e.contains("metrics.dir"),
                "{e}"
            );
        }
    }

    #[test]
    fn listen_beyond_loopback_needs_an_explicit_opt_in() {
        for addr in ["0.0.0.0:1", "[::]:1", "192.0.2.20:1", "[2001:db8::1]:1"] {
            let listen = format!("listen = \"{addr}\"\n");
            let e = err(&metrics(&listen));
            assert!(e.contains("metrics.listen_beyond_loopback"), "{addr}: {e}");
            let c = Config::parse(&metrics(&format!(
                "{listen}listen_beyond_loopback = true\n"
            )));
            assert!(
                c.unwrap()
                    .warnings()
                    .iter()
                    .any(|w| w.contains("IPAddressAllow=")),
                "{addr}"
            );
        }
        for addr in ["127.0.0.1:10070", "[::1]:10070"] {
            let c = Config::parse(&metrics(&format!("listen = \"{addr}\"\n"))).unwrap();
            assert!(c.metrics.dir.is_none());
            assert!(!c.warnings().iter().any(|w| w.contains("metrics.")));
        }
    }

    #[test]
    fn the_opt_in_without_a_listener_is_an_error() {
        let e = err(&metrics(&format!("{DIR}listen_beyond_loopback = true\n")));
        assert!(e.contains("needs metrics.listen"), "{e}");
    }

    #[test]
    fn listen_takes_no_host_name() {
        assert!(err(&metrics("listen = \"localhost:10070\"\n")).contains("listen"));
    }

    #[test]
    fn absent_guard_loads_with_no_guard() {
        let c = Config::parse(&GOOD.replace("off_guard = [\"/bin/true\"]\n", "")).unwrap();
        assert!(c.power.off_guard.is_none());
    }

    #[test]
    fn empty_guard_is_an_error() {
        assert!(Config::parse(&GOOD.replace("[\"/bin/true\"]", "[]")).is_err());
    }

    const MINIMAL: &str = r#"
[tank]
url = "https://192.0.2.10"
[tls]
pin_sha256 = "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
[metrics]
dir = "/var/lib/metrics"
[smart]
devices = ["/dev/disk/by-id/ata-*"]
[fan]
curve = [[30.0, 20.0], [50.0, 100.0]]
min_percent = 20
hysteresis_c = 2.0
max_drop_percent = 5
"#;

    #[test]
    fn minimal_config_takes_the_defaults() {
        let c = Config::parse(MINIMAL).unwrap();
        assert!(!c.tls.insecure_http);
        assert!(c.power.off_guard.is_none());
        assert_eq!(c.power.guard_timeout_secs, 30);
        assert_eq!(c.smart.smartctl, "/usr/sbin/smartctl");
        assert_eq!(c.smart.timeout_secs, 15);
    }

    #[test]
    fn minimal_http_url_is_rejected() {
        assert!(Config::parse(&MINIMAL.replace("https://", "http://")).is_err());
    }

    #[test]
    fn required_keys_stay_required() {
        for gone in [
            "url = \"https://192.0.2.10\"\n",
            "dir = \"/var/lib/metrics\"\n",
            "devices = [\"/dev/disk/by-id/ata-*\"]\n",
            "curve = [[30.0, 20.0], [50.0, 100.0]]\n",
            "min_percent = 20\n",
            "hysteresis_c = 2.0\n",
            "max_drop_percent = 5\n",
        ] {
            assert!(Config::parse(&MINIMAL.replace(gone, "")).is_err(), "{gone}");
        }
    }

    #[test]
    fn fan_mode_defaults_to_shadow() {
        let mode = |line: &str| {
            Config::parse(&MINIMAL.replace("[fan]\n", &format!("[fan]\n{line}")))
                .map(|c| c.fan.mode)
        };
        assert_eq!(mode("").unwrap(), FanMode::Shadow);
        assert_eq!(mode("mode = \"shadow\"\n").unwrap(), FanMode::Shadow);
        assert_eq!(mode("mode = \"drive\"\n").unwrap(), FanMode::Drive);
        for bad in ["\"Drive\"", "\"auto\"", "true"] {
            assert!(mode(&format!("mode = {bad}\n")).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_keys_are_errors() {
        assert!(Config::parse(&MINIMAL.replace("[metrics]\n", "[metrics]\nbogus = 1\n")).is_err());
        assert!(Config::parse(&MINIMAL.replace("[tls]\n", "[tls]\nbogus = 1\n")).is_err());
        assert!(Config::parse(&format!("{MINIMAL}[extra]\nx = 1\n")).is_err());
    }

    #[test]
    fn relative_guard_is_an_error() {
        for g in ["true", "./guard", "bin/true"] {
            let bad = GOOD.replace("\"/bin/true\"", &format!("\"{g}\""));
            assert!(Config::parse(&bad).is_err(), "{g}");
        }
    }

    const PIN_LINE: &str =
        "pin_sha256 = \"sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"\n";

    fn err(text: &str) -> String {
        Config::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn https_requires_a_pin() {
        let e = err(&GOOD.replace(PIN_LINE, ""));
        assert!(e.contains("requires tls.pin_sha256"), "{e}");
    }

    #[test]
    fn other_schemes_are_errors() {
        let e = err(&GOOD.replace("https://", "ftp://"));
        assert!(e.contains("must be https://"), "{e}");
    }

    #[test]
    fn http_needs_explicit_opt_in() {
        let bad = GOOD.replace("https://", "http://").replace(PIN_LINE, "");
        assert!(err(&bad).contains("insecure_http"));
    }

    #[test]
    fn http_with_opt_in_loads_without_a_pin() {
        let ok = GOOD
            .replace("https://", "http://")
            .replace(PIN_LINE, "")
            .replace("insecure_http = false", "insecure_http = true");
        assert!(Config::parse(&ok).unwrap().tls.pin_sha256.is_none());
    }

    #[test]
    fn http_rejects_a_pin() {
        let bad = GOOD
            .replace("https://", "http://")
            .replace("insecure_http = false", "insecure_http = true");
        assert!(err(&bad).contains("needs an https://"));
    }

    #[test]
    fn malformed_pins_are_config_errors() {
        for bad in [
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "sha1//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "sha256//not base64!",
            "sha256//AAAA",
            "sha256//AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ] {
            let e = err(&GOOD.replace(PIN_LINE, &format!("pin_sha256 = \"{bad}\"\n")));
            assert!(e.contains("tls.pin_sha256"), "{bad}: {e}");
        }
    }

    #[test]
    fn hostname_is_rejected() {
        let bad = GOOD.replace("192.0.2.10", "tank.example");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn fan_must_be_monotonic() {
        assert!(Config::parse(&GOOD.replace("[40.0, 40.0]", "[40.0, 10.0]")).is_err());
        assert!(
            Config::parse(&GOOD.replace("devices = [\"/dev/disk/by-id/ata-*\"]", "devices = []"))
                .is_err()
        );
        assert!(Config::parse(&GOOD.replace("min_percent = 20\n", "")).is_err());
    }

    #[test]
    fn curve_must_end_at_full_speed() {
        let e = err(&GOOD.replace("[50.0, 100.0]", "[50.0, 99.0]"));
        assert!(e.contains("fan.curve must end at 100"), "{e}");
    }

    #[test]
    fn max_drop_must_let_the_fan_slow_down() {
        let with = |n: u8| GOOD.replace("max_drop_percent = 5", &format!("max_drop_percent = {n}"));
        assert!(err(&with(0)).contains("fan.max_drop_percent"));
        assert!(Config::parse(&with(1)).is_ok());
    }

    #[test]
    fn smart_timeout_is_1_to_30() {
        let with = |n: u64| GOOD.replace("\ntimeout_secs = 15", &format!("\ntimeout_secs = {n}"));
        for bad in [0, 31] {
            assert!(err(&with(bad)).contains("smart.timeout_secs"), "{bad}");
        }
        assert!(Config::parse(&with(30)).is_ok());
    }

    #[test]
    fn example_config_parses() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contrib/tankard.example.toml"
        ))
        .unwrap();
        let c = Config::parse(&text).unwrap();
        assert!(c.power.off_guard.is_none(), "names a script we do not ship");
        assert_eq!(
            c.metrics.listen.map(|a| a.to_string()).as_deref(),
            Some("127.0.0.1:10070")
        );
        assert!(c.metrics.dir.is_none());
    }

    #[test]
    fn names() {
        assert!(valid_name("tank-1") && valid_name("a"));
        assert!(!valid_name("") && !valid_name("-a") && !valid_name("A") && !valid_name("a b"));
    }
}
