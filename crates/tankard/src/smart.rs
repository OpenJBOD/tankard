//! Drive temperatures from smartctl. `-n standby` keeps polling from spinning a drive up.

use crate::proc::{Outcome, run};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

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

pub fn parse(json: &str) -> Reading {
    let Ok(o) = serde_json::from_str::<Out>(json) else {
        return Reading::Unknown;
    };
    if o.smartctl
        .messages
        .iter()
        .any(|m| m.string.to_ascii_uppercase().contains("STANDBY"))
    {
        return Reading::Standby;
    }
    match o.temperature.and_then(|t| t.current) {
        Some(c) if c.is_finite() && (-50.0..=150.0).contains(&c) => Reading::Celsius(c),
        _ => Reading::Unknown,
    }
}

/// Read one device. smartctl exit status is a bitmask: bits 0 to 2 mean the
/// command failed or the drive is asleep (standby is exit 2 with a message),
/// the upper bits only report drive health, so they do not void the reading.
pub fn read(smartctl: &str, dev: &str, timeout: Duration) -> Reading {
    let argv = [
        smartctl.to_owned(),
        "--json".into(),
        "-n".into(),
        "standby".into(),
        "-A".into(),
        dev.to_owned(),
    ];
    match run(&argv, timeout) {
        Outcome::Exit(_, out) => parse(&out),
        _ => Reading::Unknown,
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
        assert_eq!(parse(j), Reading::Celsius(34.0));
    }

    #[test]
    fn standby_is_cool_not_unknown() {
        let j = r#"{"smartctl":{"exit_status":2,"messages":[{"string":"Device is in STANDBY mode, exit(2)","severity":"information"}]}}"#;
        assert_eq!(parse(j), Reading::Standby);
        assert_eq!(
            hottest(&[Reading::Standby, Reading::Celsius(30.0)], 20.0),
            Some(30.0)
        );
        assert_eq!(hottest(&[Reading::Standby], 20.0), Some(20.0));
    }

    #[test]
    fn failure_is_unknown() {
        assert_eq!(parse("not json"), Reading::Unknown);
        assert_eq!(parse(r#"{"smartctl":{"exit_status":1}}"#), Reading::Unknown);
        assert_eq!(
            parse(r#"{"temperature":{"current":900}}"#),
            Reading::Unknown
        );
        assert_eq!(hottest(&[], 20.0), None);
        assert_eq!(
            hottest(&[Reading::Celsius(30.0), Reading::Unknown], 20.0),
            None
        );
        assert_eq!(
            read("/nonexistent/smartctl", "/dev/x", Duration::from_secs(1)),
            Reading::Unknown
        );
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
