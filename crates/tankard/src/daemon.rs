//! The daemon: poll, textfile metrics, shadow fan loop. Holds a `Reader`, so it cannot write.

use crate::client::{self, DeviceInfo, Reader};
use crate::config::Config;
use crate::fan::{self, Controller, Params, interpolate};
use crate::metrics::{self, FanShadow, Snapshot};
use crate::smart::{self, Reading};
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub struct Intervals {
    pub board: Duration,
    pub smart: Duration,
}

impl Default for Intervals {
    fn default() -> Self {
        Intervals {
            board: Duration::from_secs(10),
            smart: Duration::from_secs(60),
        }
    }
}

pub struct Daemon<'a> {
    name: &'a str,
    cfg: &'a Config,
    client: Reader,
    controller: Controller,
    intervals: Intervals,
    drives: Vec<(String, Reading)>,
    last_smart: Option<Instant>,
    tank_curve: Option<Vec<(f64, f64)>>,
    prev_uptime: Option<u64>,
    reboots_seen: u64,
    board_ok: Option<bool>,
    firmware: Option<DeviceInfo>,
    /// Last error logged per board read; a success clears it.
    failing: BTreeMap<&'static str, String>,
}

fn log(level: u8, msg: &str) {
    eprintln!("<{level}>tankard: {msg}");
}

/// True when `what` fails with an error not logged yet. A success clears it.
fn news(
    failing: &mut BTreeMap<&'static str, String>,
    what: &'static str,
    error: Option<&str>,
) -> bool {
    match error {
        None => {
            failing.remove(what);
            false
        }
        Some(e) => failing.insert(what, e.to_owned()).as_deref() != Some(e),
    }
}

impl<'a> Daemon<'a> {
    pub fn new(
        name: &'a str,
        cfg: &'a Config,
        client: Reader,
        intervals: Intervals,
    ) -> Result<Daemon<'a>, String> {
        let controller = Controller::new(
            cfg.fan_curve()?,
            Params {
                min_percent: cfg.fan.min_percent,
                hysteresis_c: cfg.fan.hysteresis_c,
                max_drop: cfg.fan.max_drop_percent,
            },
        );
        Ok(Daemon {
            name,
            cfg,
            client,
            controller,
            intervals,
            drives: Vec::new(),
            last_smart: None,
            tank_curve: None,
            prev_uptime: None,
            reboots_seen: 0,
            board_ok: None,
            firmware: None,
            failing: BTreeMap::new(),
        })
    }

    /// Log a failed board read once, and again only when the error changes.
    fn note<T>(&mut self, what: &'static str, r: Result<T, client::Error>) -> Option<T> {
        let e = r.as_ref().err().map(ToString::to_string);
        if news(&mut self.failing, what, e.as_deref()) {
            log(4, &format!("board read failed: {}", e.unwrap_or_default()));
        }
        r.ok()
    }

    pub fn tick(&mut self, now: Instant, unix: u64, beat: &mut dyn FnMut()) -> std::io::Result<()> {
        let r = self.client.status();
        let status = self.note("status", r);
        if status.is_some() && self.board_ok != Some(true) {
            log(6, "board reachable");
        }
        self.board_ok = Some(status.is_some());
        if let Some(s) = &status {
            if fan::board_rebooted(self.prev_uptime, s.uptime) {
                self.reboots_seen += 1;
                log(5, "board rebooted");
                self.firmware = None;
            }
            self.prev_uptime = Some(s.uptime);
        }
        if status.is_some() && self.firmware.is_none() {
            let r = self.client.device_info();
            self.firmware = self.note("device_info", r);
        }
        // An unrecognised state is unknown (None), like a failed read: never off.
        let powered = status.as_ref().and_then(|s| match s.power.state.as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        });

        if powered == Some(false) {
            self.drives.clear();
            self.last_smart = None;
        } else if self
            .last_smart
            .is_none_or(|t| now.duration_since(t) >= self.intervals.smart)
        {
            self.last_smart = Some(now);
            self.read_smart(status.is_some(), beat);
        }
        beat();

        let (mut board_temp, mut tach_valid) = (None, None);
        if status.is_some() {
            let r = self.client.temp();
            board_temp = self.note("temp", r).map(|t| t.active_temperature);
            let r = self.client.fan();
            tach_valid = self.note("fan", r).and_then(|f| f.fan.tach_valid);
        }
        let floor = match (&self.tank_curve, board_temp) {
            (Some(c), Some(t)) => Some(interpolate(c, t)),
            _ => None,
        };
        let readings: Vec<Reading> = self.drives.iter().map(|(_, r)| *r).collect();
        let cool = self.controller.curve().lowest_temp();
        let (target, mode) = if powered == Some(false) {
            (self.cfg.fan.min_percent, "unpowered")
        } else {
            (
                self.controller.step(smart::hottest(&readings, cool), floor),
                "shadow",
            )
        };
        let fan = FanShadow {
            inputs: self
                .drives
                .iter()
                .filter_map(|(d, r)| match r {
                    Reading::Celsius(c) => Some((d.clone(), *c)),
                    Reading::Standby => Some((d.clone(), cool)),
                    Reading::Unknown => None,
                })
                .collect(),
            target_percent: target,
            mode,
        };
        let body = metrics::render(
            self.name,
            unix,
            &Snapshot {
                status: status.as_ref(),
                tach_valid,
                firmware: self.firmware.as_ref(),
                drives: &self.drives,
                fan: &fan,
                reboots_seen: self.reboots_seen,
            },
        );
        metrics::write(&self.cfg.metrics.dir, self.name, &body)
    }

    fn read_smart(&mut self, board_up: bool, beat: &mut dyn FnMut()) {
        if board_up {
            match self.client.settings() {
                Ok(s) => self.tank_curve = Some(s.environment.curve_points()),
                Err(e) => log(4, &format!("settings read failed: {e}")),
            }
        }
        let timeout = Duration::from_secs(self.cfg.smart.timeout_secs);
        let mut seen = Vec::new();
        for pat in &self.cfg.smart.devices {
            let found = smart::expand(pat);
            if found.is_empty() {
                log(4, &format!("no device matches {pat}"));
                seen.push((pat.clone(), Reading::Unknown));
            }
            for p in found {
                let d = p.to_string_lossy().into_owned();
                let name = p
                    .file_name()
                    .map_or(d.clone(), |n| n.to_string_lossy().into_owned());
                seen.push((name, smart::read(&self.cfg.smart.smartctl, &d, timeout)));
                beat();
            }
        }
        self.drives = seen;
    }
}

/// Never returns Ok. READY after the first round, WATCHDOG after every round.
pub fn run(name: &str, cfg: &Config, token: &str, intervals: Intervals) -> Result<(), String> {
    let client = Reader::new(&cfg.tank.url, token, &cfg.tls).map_err(|e| e.to_string())?;
    let mut d = Daemon::new(name, cfg, client, intervals)?;
    let mut ready = false;
    let mut beat = || {
        let _ = crate::notify::notify("WATCHDOG=1");
    };
    loop {
        let start = Instant::now();
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |t| t.as_secs());
        if let Err(e) = d.tick(start, unix, &mut beat) {
            log(3, &format!("metrics write failed: {e}"));
        }
        if !ready {
            let _ = crate::notify::notify("READY=1");
            ready = true;
        }
        beat();
        while start.elapsed() < intervals.board {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_read_is_news_once_per_change() {
        let mut f = BTreeMap::new();
        assert!(news(&mut f, "fan", Some("500")));
        assert!(!news(&mut f, "fan", Some("500")));
        assert!(news(&mut f, "temp", Some("500")));
        assert!(news(&mut f, "fan", Some("401")));
        assert!(!news(&mut f, "fan", None));
        assert!(news(&mut f, "fan", Some("401")));
    }
}
