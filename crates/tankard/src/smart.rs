//! Drive temperatures from smartctl. `-n standby` keeps polling from spinning a drive up.

use crate::client::one_line;
use crate::config::SmartSection;
use crate::proc::{Outcome, run_tracked};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Celsius(f64),
    Standby,
    Unknown,
}

#[derive(Debug, Deserialize)]
struct Out {
    #[serde(default)]
    smartctl: Meta,
    temperature: Option<Temp>,
}

#[derive(Debug, Default, Deserialize)]
struct Meta {
    #[serde(default)]
    messages: Vec<Msg>,
}

#[derive(Debug, Deserialize)]
struct Msg {
    #[serde(default)]
    string: String,
}

#[derive(Debug, Deserialize)]
struct Temp {
    current: Option<f64>,
}

/// A temperature or standby, else why there is none.
pub fn parse(json: &str) -> Result<Reading, String> {
    let Ok(o) = serde_json::from_str::<Out>(json) else {
        return Err("no JSON in the answer".into());
    };
    if o.smartctl
        .messages
        .iter()
        .any(|m| m.string.to_ascii_uppercase().contains("STANDBY"))
    {
        return Ok(Reading::Standby);
    }
    match o.temperature.and_then(|t| t.current) {
        Some(c) if c.is_finite() && (-50.0..=150.0).contains(&c) => Ok(Reading::Celsius(c)),
        Some(c) => Err(format!("impossible temperature {c}")),
        None => {
            let said: Vec<_> = o.smartctl.messages.into_iter().map(|m| m.string).collect();
            Err(one_line(&format!("no temperature: {}", said.join("; ")))
                .trim_end_matches(": ")
                .to_owned())
        }
    }
}

/// Children that outlived their kill, by device path.
type Stuck = BTreeMap<String, Child>;

/// Read one device. smartctl exit status is a bitmask: bits 0 to 2 mean the
/// command failed or the drive is asleep (standby is exit 2 with a message),
/// the upper bits only report drive health, so they do not void the reading.
fn read(
    smartctl: &str,
    dev: &str,
    timeout: Duration,
    stuck: &mut Stuck,
) -> Result<Reading, String> {
    if stuck.contains_key(dev) {
        return Err("skipped, the last smartctl is still stuck".into());
    }
    let argv = [
        smartctl.to_owned(),
        "--json".into(),
        "-n".into(),
        "standby".into(),
        "-A".into(),
        dev.to_owned(),
    ];
    let (outcome, left) = run_tracked(&argv, timeout);
    if let Some(child) = left {
        stuck.insert(dev.to_owned(), child);
    }
    match outcome {
        Outcome::Exit(code, out) => {
            parse(&out).map_err(|why| format!("smartctl exit {code}, {why}"))
        }
        Outcome::Signal => Err("smartctl was killed by a signal".into()),
        Outcome::Timeout => Err(format!("no answer in {} s", timeout.as_secs())),
        Outcome::Spawn(e) => Err(format!("cannot run {e}")),
    }
}

/// One pass over all drives.
pub struct Round {
    pub started: Instant,
    pub drives: Vec<(String, Reading)>,
    /// Why each unknown drive is unknown.
    pub failed: BTreeMap<String, String>,
}

fn round(cfg: &SmartSection, started: Instant, stuck: &mut Stuck) -> Round {
    stuck.retain(|_, child| matches!(child.try_wait(), Ok(None)));
    let timeout = Duration::from_secs(cfg.timeout_secs);
    let mut drives = Vec::new();
    let mut failed = BTreeMap::new();
    for pat in &cfg.devices {
        let found = expand(pat);
        if found.is_empty() {
            failed.insert(pat.clone(), "no device matches".into());
            drives.push((pat.clone(), Reading::Unknown));
        }
        for p in found {
            let d = p.to_string_lossy().into_owned();
            let name = p
                .file_name()
                .map_or(d.clone(), |n| n.to_string_lossy().into_owned());
            let reading = read(&cfg.smartctl, &d, timeout, stuck).unwrap_or_else(|why| {
                failed.insert(name.clone(), why);
                Reading::Unknown
            });
            drives.push((name, reading));
        }
    }
    Round {
        started,
        drives,
        failed,
    }
}

/// smartctl on its own thread, so a slow or stuck drive never holds up the caller.
pub struct Poller {
    ask: Sender<Instant>,
    done: Receiver<Round>,
    busy: bool,
}

impl Poller {
    pub fn new(cfg: SmartSection) -> Poller {
        let (ask, asked) = mpsc::channel();
        let (tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stuck = Stuck::new();
            for started in asked {
                if tx.send(round(&cfg, started, &mut stuck)).is_err() {
                    return;
                }
            }
        });
        Poller {
            ask,
            done,
            busy: false,
        }
    }

    /// True from `start` until `finished` returns that round.
    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn start(&mut self, now: Instant) {
        self.busy = self.ask.send(now).is_ok();
    }

    /// The round that ended, waiting at most `wait` for it.
    pub fn finished(&mut self, wait: Duration) -> Option<Round> {
        let round = self.done.recv_timeout(wait).ok()?;
        self.busy = false;
        Some(round)
    }
}

pub fn expand(pattern: &str) -> Vec<PathBuf> {
    let path = std::path::Path::new(pattern);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    if !name.contains(['*', '?']) {
        return if path.exists() {
            vec![path.into()]
        } else {
            Vec::new()
        };
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| matches(name, n) && !is_partition(n))
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// by-id links to partitions end in `-part<N>`; only whole drives are read.
fn is_partition(n: &str) -> bool {
    n.rsplit_once("-part")
        .is_some_and(|(_, d)| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

fn matches(pat: &str, s: &str) -> bool {
    fn go(p: &[u8], s: &[u8]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((b'*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
            Some((b'?', rest)) => !s.is_empty() && go(rest, &s[1..]),
            Some((c, rest)) => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    go(pat.as_bytes(), s.as_bytes())
}

pub fn hottest(readings: &[Reading], cool: f64) -> Option<f64> {
    if readings.is_empty() || readings.contains(&Reading::Unknown) {
        return None;
    }
    readings
        .iter()
        .map(|r| match r {
            Reading::Celsius(c) => *c,
            _ => cool,
        })
        .reduce(f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_temperature() {
        let j = r#"{"smartctl":{"exit_status":0},"temperature":{"current":34}}"#;
        assert_eq!(parse(j), Ok(Reading::Celsius(34.0)));
    }

    #[test]
    fn standby_is_cool_not_unknown() {
        let j = r#"{"smartctl":{"exit_status":2,"messages":[{"string":"Device is in STANDBY mode, exit(2)","severity":"information"}]}}"#;
        assert_eq!(parse(j), Ok(Reading::Standby));
        assert_eq!(
            hottest(&[Reading::Standby, Reading::Celsius(30.0)], 20.0),
            Some(30.0)
        );
        assert_eq!(hottest(&[Reading::Standby], 20.0), Some(20.0));
    }

    #[test]
    fn failure_is_unknown() {
        assert!(parse("not json").is_err());
        assert_eq!(
            parse(r#"{"smartctl":{"exit_status":1}}"#).unwrap_err(),
            "no temperature"
        );
        assert!(parse(r#"{"temperature":{"current":900}}"#).is_err());
        let j = r#"{"smartctl":{"messages":[{"string":"Smartctl open device: /dev/x failed: No such device","severity":"error"}],"exit_status":2}}"#;
        assert_eq!(
            parse(j).unwrap_err(),
            "no temperature: Smartctl open device: /dev/x failed: No such device"
        );
        assert_eq!(hottest(&[], 20.0), None);
        assert_eq!(
            hottest(&[Reading::Celsius(30.0), Reading::Unknown], 20.0),
            None
        );
        let why = read(
            "/nonexistent/smartctl",
            "/dev/x",
            Duration::from_secs(1),
            &mut Stuck::new(),
        )
        .unwrap_err();
        assert!(
            why.starts_with("cannot run /nonexistent/smartctl: "),
            "{why}"
        );
    }

    /// `/bin/cat` stands in for smartctl: it runs, and it is not JSON.
    #[test]
    fn a_stuck_drive_is_skipped_until_its_smartctl_is_gone() {
        let cfg = SmartSection {
            smartctl: "/bin/cat".into(),
            devices: vec!["/dev/null".into(), "/dev/zero".into()],
            timeout_secs: 5,
        };
        let why = |stuck: &mut Stuck| {
            let r = round(&cfg, Instant::now(), stuck);
            assert!(r.drives.iter().all(|(_, d)| *d == Reading::Unknown));
            (r.failed["null"].clone(), r.failed["zero"].clone())
        };
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut stuck = Stuck::from([("/dev/null".to_owned(), child)]);
        let (null, zero) = why(&mut stuck);
        assert!(null.contains("still stuck"), "{null}");
        assert!(zero.starts_with("smartctl exit 1, "), "{zero}");
        stuck.get_mut("/dev/null").unwrap().kill().unwrap();
        stuck.get_mut("/dev/null").unwrap().wait().unwrap();
        let (null, _) = why(&mut stuck);
        assert!(null.starts_with("smartctl exit 1, "), "{null}");
        assert!(stuck.is_empty());
    }

    #[test]
    fn glob() {
        assert!(is_partition("ata-X-part1") && !is_partition("ata-X"));
        assert!(matches("ata-*", "ata-X1"));
        assert!(!matches("ata-*", "nvme-X1"));
        assert!(matches("a?c*", "abcd"));
        assert!(!matches("a?c", "ac"));
    }
}
