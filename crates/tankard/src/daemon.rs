//! The daemon: poll, metrics, shadow fan loop. Holds a `Reader`, so it cannot write.

use crate::client::{self, DeviceInfo, Reader};
use crate::config::Config;
use crate::fan::{self, Controller, Params, interpolate};
use crate::metrics::{self, FanShadow, Snapshot};
use crate::serve::{self, Page};
use crate::smart::{self, Poller, Reading};
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub struct Intervals {
    pub board: Duration,
    /// Drive temperatures count as unknown once they are two of these old.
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
    page: Page,
    controller: Controller,
    intervals: Intervals,
    smart: Poller,
    drives: Vec<(String, Reading)>,
    /// Start of the round `drives` came from.
    drives_at: Option<Instant>,
    /// Start of the last round asked for.
    last_smart: Option<Instant>,
    /// Why each unknown drive is unknown, as last logged.
    unread: BTreeMap<String, String>,
    tank_curve: Option<Vec<(f64, f64)>>,
    prev_uptime: Option<u64>,
    reboots_seen: u64,
    board_ok: Option<bool>,
    firmware: Option<DeviceInfo>,
    /// Last error logged per board read; a success clears it.
    failing: BTreeMap<&'static str, String>,
}

pub(crate) fn log(level: u8, msg: &str) {
    eprintln!("<{level}>tankard: {msg}");
}

/// True when `what` fails with an error not logged yet. A success clears it.
pub(crate) fn news(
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
            page: Page::default(),
            controller,
            intervals,
            smart: Poller::new(cfg.smart.clone()),
            drives: Vec::new(),
            drives_at: None,
            last_smart: None,
            unread: BTreeMap::new(),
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
        // One read can take 20 s, and systemd waits 60 s for a beat.
        beat();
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
            beat();
        }
        // An unrecognised state is unknown (None), like a failed read: never off.
        let powered = status.as_ref().and_then(|s| match s.power.state.as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        });

        self.take_round(Duration::ZERO);
        if powered == Some(false) {
            self.drives.clear();
            self.drives_at = None;
            self.last_smart = None;
        } else if !self.smart.busy()
            && self
                .last_smart
                .is_none_or(|t| now.duration_since(t) >= self.intervals.smart)
        {
            self.last_smart = Some(now);
            if status.is_some() {
                match self.client.settings() {
                    Ok(s) => self.tank_curve = Some(s.environment.curve_points()),
                    Err(e) => log(4, &format!("settings read failed: {e}")),
                }
                beat();
            }
            self.smart.start(now);
            // Without this the first target is always 100, and it takes minutes to ramp down.
            if self.drives.is_empty() {
                self.take_round(self.intervals.board / 2);
            }
        }
        let limit = self.intervals.smart * 2;
        let late = self
            .drives_at
            .is_some_and(|t| now.duration_since(t) > limit);
        if news(&mut self.failing, "smartctl", late.then_some("late")) {
            log(
                4,
                &format!(
                    "drive temperatures are over {} s old, counted as unknown",
                    limit.as_secs()
                ),
            );
        }
        if late {
            for (_, r) in &mut self.drives {
                *r = Reading::Unknown;
            }
        }
        beat();

        let (mut board_temp, mut tach_valid) = (None, None);
        if status.is_some() {
            let r = self.client.temp();
            // The board answers 0.0 with source "none" when no probe reads.
            board_temp = self
                .note("temp", r)
                .filter(|t| matches!(t.active_source.as_str(), "onboard" | "header" | "rp2040"))
                .map(|t| t.active_temperature);
            beat();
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
        self.page.set(&body);
        match &self.cfg.metrics.dir {
            Some(dir) => metrics::write(dir, self.name, &body),
            None => Ok(()),
        }
    }

    /// Take over the smartctl round that ended. One asked for before a power off is dropped.
    fn take_round(&mut self, wait: Duration) {
        let Some(round) = self.smart.finished(wait) else {
            return;
        };
        if self.last_smart != Some(round.started) {
            return;
        }
        for line in new_failures(&self.unread, &round.failed) {
            log(4, &line);
        }
        self.unread = round.failed;
        self.drives = round.drives;
        self.drives_at = Some(round.started);
    }
}

/// One log line per reason, naming the drives that did not have it last round.
fn new_failures(before: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> Vec<String> {
    let mut by_reason: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (drive, why) in now {
        if before.get(drive) != Some(why) {
            by_reason.entry(why).or_default().push(drive);
        }
    }
    by_reason
        .iter()
        .map(|(why, drives)| format!("drive read failed: {}: {why}", drives.join(", ")))
        .collect()
}

/// Never returns Ok. READY once `metrics.dir` takes a file and `metrics.listen` is
/// bound, before the first poll;
/// WATCHDOG at every poll, however long smartctl takes.
pub fn run(name: &str, cfg: &Config, token: &str, intervals: Intervals) -> Result<(), String> {
    let client = Reader::new(&cfg.tank.url, token, &cfg.tls).map_err(|e| e.to_string())?;
    let mut d = Daemon::new(name, cfg, client, intervals)?;
    if let Some(dir) = &cfg.metrics.dir {
        metrics::probe(dir, name)
            .map_err(|e| format!("cannot write to metrics.dir {}: {e}", dir.display()))?;
    }
    if let Some(addr) = cfg.metrics.listen {
        let bound = serve::start(addr, d.page.clone())
            .map_err(|e| format!("cannot listen on metrics.listen {addr}: {e}"))?;
        log(6, &format!("metrics on http://{bound}/metrics"));
    }
    let _ = crate::notify::notify("READY=1");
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
    fn drive_failures_are_grouped_and_logged_once_per_change() {
        let map = |v: &[(&str, &str)]| -> BTreeMap<String, String> {
            v.iter().map(|(d, w)| ((*d).into(), (*w).into())).collect()
        };
        let gone = map(&[("d1", "cannot run"), ("d2", "cannot run")]);
        assert_eq!(
            new_failures(&map(&[]), &gone),
            ["drive read failed: d1, d2: cannot run"]
        );
        assert!(new_failures(&gone, &gone).is_empty());
        assert_eq!(
            new_failures(&gone, &map(&[("d1", "cannot run"), ("d2", "no answer")])),
            ["drive read failed: d2: no answer"]
        );
        assert!(new_failures(&gone, &map(&[])).is_empty());
    }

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
