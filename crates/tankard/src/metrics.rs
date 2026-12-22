//! The Prometheus text, label `tank="<name>"` on every series, and the textfile
//! output, one file per instance. Writes are atomic: a temp file in the same
//! directory, synced, then renamed over the target.

use crate::client::{DeviceInfo, Status};
use crate::smart::Reading;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// What the fan loop concluded this round.
#[derive(Debug, Clone, PartialEq)]
pub struct FanShadow {
    /// Per-drive input in Celsius (standby shown as the cool value); unknown
    /// drives are absent.
    pub inputs: Vec<(String, f64)>,
    pub target_percent: u8,
    pub mode: &'static str,
}

pub struct Snapshot<'a> {
    pub status: Option<&'a Status>,
    /// From `/api/fan`; `None` when that read failed or the firmware does not send it.
    pub tach_valid: Option<bool>,
    /// From `/api/device_info`; `None` when that read failed.
    pub firmware: Option<&'a DeviceInfo>,
    pub drives: &'a [(String, Reading)],
    pub fan: &'a FanShadow,
    /// Uptime regressions seen since tankard started.
    pub reboots_seen: u64,
    /// `None` in shadow mode; else whether the board took this round's target.
    pub driving: Option<bool>,
    /// Drive mode, once the settings were read: external control is on and the
    /// board will not end it by itself soon.
    pub held_without_timeout: Option<bool>,
}

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

struct Out<'a> {
    tank: &'a str,
    s: String,
}

impl Out<'_> {
    /// One metric family. `series` is `(extra labels, value)`.
    fn family(&mut self, name: &str, kind: &str, help: &str, series: &[(String, String)]) {
        if series.is_empty() {
            return;
        }
        self.s
            .push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
        for (extra, val) in series {
            self.s.push_str(&format!(
                "{name}{{tank=\"{}\"{extra}}} {val}\n",
                esc(self.tank)
            ));
        }
    }
    fn gauge(&mut self, name: &str, help: &str, val: impl ToString) {
        self.family(name, "gauge", help, &[(String::new(), val.to_string())]);
    }
}

fn dev(d: &str) -> String {
    format!(",device=\"{}\"", esc(d))
}

/// Render the metrics text. `now` is unix seconds.
pub fn render(tank: &str, now: u64, snap: &Snapshot) -> String {
    let mut o = Out {
        tank,
        s: String::new(),
    };
    o.gauge(
        "tankard_up",
        "1 when the last poll of the board succeeded.",
        u8::from(snap.status.is_some()),
    );
    o.gauge(
        "tankard_last_poll_timestamp_seconds",
        "Unix time of the last poll attempt.",
        now,
    );
    if let Some(s) = snap.status {
        o.gauge("openjbod_uptime_seconds", "Board uptime.", s.uptime / 1000);
        o.gauge(
            "openjbod_fan_valid",
            "1 when the board can read its fan controller; at 0 the other openjbod_fan series are absent.",
            u8::from(s.fan.valid),
        );
        if s.fan.valid {
            o.gauge("openjbod_fan_rpm", "Fan speed.", s.fan.rpm);
            o.gauge("openjbod_fan_percent", "Fan duty.", s.fan.speed_percent);
            o.gauge(
                "openjbod_fan_fault",
                "1 when the fan reports a fault.",
                u8::from(s.fan.fault),
            );
        }
        o.gauge(
            "openjbod_powered",
            "1 when the shelf is powered on.",
            u8::from(s.power.state == "on"),
        );
    }
    if let Some(v) = snap.firmware {
        o.family(
            "openjbod_info",
            "gauge",
            "Always 1; the firmware version and build string are labels.",
            &[(
                format!(
                    ",firmware_version=\"{}\",build=\"{}\"",
                    esc(&v.firmware_version),
                    esc(&v.version)
                ),
                "1".into(),
            )],
        );
    }
    if let Some(v) = snap.tach_valid
        && snap.status.is_none_or(|s| s.fan.valid)
    {
        o.gauge(
            "openjbod_fan_tach_valid",
            "1 when the board reads a valid fan tachometer signal.",
            u8::from(v),
        );
    }
    let temps: Vec<_> = snap
        .drives
        .iter()
        .filter_map(|(d, r)| match r {
            Reading::Celsius(c) => Some((dev(d), c.to_string())),
            _ => None,
        })
        .collect();
    o.family(
        "tankard_drive_temp_celsius",
        "gauge",
        "Drive temperature from smartctl.",
        &temps,
    );
    let flag = |f: fn(&Reading) -> bool| -> Vec<(String, String)> {
        snap.drives
            .iter()
            .map(|(d, r)| (dev(d), u8::from(f(r)).to_string()))
            .collect()
    };
    o.family(
        "tankard_drive_standby",
        "gauge",
        "1 when the drive is in standby (not read, counted as cool).",
        &flag(|r| *r == Reading::Standby),
    );
    o.family(
        "tankard_drive_read_ok",
        "gauge",
        "1 when smartctl gave a usable answer (a temperature or standby).",
        &flag(|r| *r != Reading::Unknown),
    );
    let f = snap.fan;
    let inputs: Vec<_> = f
        .inputs
        .iter()
        .map(|(d, c)| (dev(d), c.to_string()))
        .collect();
    o.family(
        "tankard_fan_input_celsius",
        "gauge",
        "Per-drive input to the fan loop; standby is shown as the cool value.",
        &inputs,
    );
    o.gauge(
        "tankard_fan_target_percent",
        "Duty the fan loop computes. Written to the board only with fan.mode = drive.",
        f.target_percent,
    );
    o.family(
        "tankard_fan_mode",
        "gauge",
        "Fan loop mode.",
        &[(format!(",mode=\"{}\"", f.mode), "1".into())],
    );
    if let Some(v) = snap.driving {
        o.gauge(
            "tankard_fan_driving",
            "1 when the board took this round's computed target; only with fan.mode = drive.",
            u8::from(v),
        );
    }
    if let Some(v) = snap.held_without_timeout {
        o.gauge(
            "tankard_fan_held_without_timeout",
            "1 when external control is on with no timeout of 300 s or less, so the fan can stay at an old duty; only with fan.mode = drive.",
            u8::from(v),
        );
    }
    o.family(
        "tankard_board_reboots_seen_total",
        "counter",
        "Board reboots seen (uptime went backwards) since tankard started.",
        &[(String::new(), snap.reboots_seen.to_string())],
    );
    o.s
}

/// File name for an instance inside the textfile directory.
pub fn file_name(tank: &str) -> String {
    format!("tankard-{tank}.prom")
}

/// Write the temp file next to the target.
fn write_tmp(dir: &Path, tank: &str, body: &str) -> io::Result<PathBuf> {
    let tmp = dir.join(format!(".{}.tmp", file_name(tank)));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    Ok(tmp)
}

/// Write `body` atomically into `dir`.
pub fn write(dir: &Path, tank: &str, body: &str) -> io::Result<()> {
    std::fs::rename(write_tmp(dir, tank, body)?, dir.join(file_name(tank)))
}

/// Check that `dir` takes a file, and leave nothing behind.
pub fn probe(dir: &Path, tank: &str) -> io::Result<()> {
    std::fs::remove_file(write_tmp(dir, tank, "probe\n")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    static DUMMY: FanShadow = FanShadow {
        inputs: Vec::new(),
        target_percent: 100,
        mode: "shadow",
    };

    fn none() -> Snapshot<'static> {
        Snapshot {
            status: None,
            tach_valid: None,
            firmware: None,
            drives: &[],
            fan: &DUMMY,
            reboots_seen: 0,
            driving: None,
            held_without_timeout: None,
        }
    }

    #[test]
    fn probe_leaves_nothing_and_needs_the_directory() {
        let dir = std::env::temp_dir().join(format!("tankard-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        probe(&dir, "a").unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(&dir).unwrap();
        assert!(probe(&dir, "a").is_err());
    }

    #[test]
    fn down_board_has_up_zero_and_label() {
        let out = render("shelf-a", 100, &none());
        assert!(out.contains("tankard_up{tank=\"shelf-a\"} 0\n"));
        assert!(out.contains("tankard_last_poll_timestamp_seconds{tank=\"shelf-a\"} 100\n"));
        assert!(
            out.lines()
                .filter(|l| !l.starts_with('#'))
                .all(|l| l.contains("tank=\"shelf-a\""))
        );
    }

    #[test]
    fn tach_valid_gauge_follows_fan_endpoint() {
        let body = |fan_valid: bool, tach: Option<bool>| {
            let mut status: crate::client::Status = serde_json::from_str(
                r#"{"uptime": 1, "temperature": {"valid": true, "active_source": "onboard"},
                    "fan": {"valid": true, "rpm": 0, "speed_percent": 40, "fault": true},
                    "power": {"state": "on"}, "beacon": false}"#,
            )
            .unwrap();
            status.fan.valid = fan_valid;
            render(
                "shelf-a",
                1,
                &Snapshot {
                    status: Some(&status),
                    tach_valid: tach,
                    firmware: None,
                    drives: &[],
                    fan: &DUMMY,
                    reboots_seen: 0,
                    driving: None,
                    held_without_timeout: None,
                },
            )
        };
        assert!(body(true, Some(false)).contains("openjbod_fan_tach_valid{tank=\"shelf-a\"} 0\n"));
        assert!(body(true, Some(true)).contains("openjbod_fan_tach_valid{tank=\"shelf-a\"} 1\n"));
        assert!(!body(true, None).contains("openjbod_fan_tach_valid"));
        assert!(!body(false, Some(true)).contains("openjbod_fan_tach_valid"));
    }

    #[test]
    fn labels_are_escaped() {
        let drives = [("a\"b".to_owned(), Reading::Celsius(30.0))];
        let info = DeviceInfo {
            serial: "s".into(),
            version: "b\"c".into(),
            firmware_version: "a\"b".into(),
            board_revision: "r".into(),
        };
        let out = render(
            "t",
            1,
            &Snapshot {
                status: None,
                tach_valid: None,
                firmware: Some(&info),
                drives: &drives,
                fan: &DUMMY,
                reboots_seen: 0,
                driving: None,
                held_without_timeout: None,
            },
        );
        assert!(out.contains("device=\"a\\\"b\""));
        assert!(out.contains("firmware_version=\"a\\\"b\",build=\"b\\\"c\""));
    }

    #[test]
    fn atomic_write_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("tankard-prom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "a", "x\n").unwrap();
        write(&dir, "a", "y\n").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("tankard-a.prom")]);
        assert_eq!(
            std::fs::read_to_string(dir.join("tankard-a.prom")).unwrap(),
            "y\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
