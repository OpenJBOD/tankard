//! The daemon: poll, metrics, fan loop. Holds a `Reader`, so it cannot write;
//! drive mode adds a `FanWriter`, which can only set the fan.

use crate::client::{self, DeviceInfo, Environment, FanWriter, Reader};
use crate::config::{Config, FanMode};
use crate::fan::{self, Controller, Params, interpolate};
use crate::metrics::{self, FanShadow, Snapshot};
use crate::serve::{self, Page};
use crate::smart::{self, Poller, Reading};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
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
    environment: Option<Environment>,
    writer: Option<FanWriter>,
    /// A target may be on the board and has not been handed back at 100.
    holding: bool,
    /// `expires` of the last settings read (drive mode).
    expires: Option<bool>,
    refusal: Option<&'static str>,
    set_failed: bool,
    /// The last tick's computed target reached the board.
    landed: bool,
    /// Drives seen since the shelf was last off (drive mode).
    known_drives: BTreeSet<String>,
    prev_uptime: Option<u64>,
    reboots_seen: u64,
    board_ok: Option<bool>,
    firmware: Option<DeviceInfo>,
    /// Last error logged per board read; a success clears it.
    failing: BTreeMap<&'static str, String>,
}

/// A silent host must not hold a duty for longer than this.
const MAX_EXTERNAL_TIMEOUT_S: u64 = 300;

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

/// Why drive mode must not run against these settings; `None` when it may.
/// `tick` is the poll interval, so the board's timeout spans at least three posts.
fn drive_refusal(env: Option<&Environment>, tick: Duration) -> Option<&'static str> {
    let Some(env) = env else {
        return Some("board settings unknown");
    };
    let int = |key: &str| env.other.get(key).and_then(Value::as_u64);
    let Some(timeout) = int("fan_external_timeout_s") else {
        return Some("board does not advertise an integer fan_external_timeout_s");
    };
    if u128::from(timeout) * 1000 < 3 * tick.as_millis() {
        return Some("fan_external_timeout_s is shorter than three poll intervals");
    }
    if timeout > MAX_EXTERNAL_TIMEOUT_S {
        return Some("fan_external_timeout_s is longer than 300 seconds");
    }
    if !env.use_external_fan_control {
        return Some("external fan control is off");
    }
    if !int("fan_cal_min_spin_percent").is_some_and(|v| (1..=100).contains(&v)) {
        return Some("no stored fan calibration");
    }
    None
}

/// Whether the board drops a posted duty for its own curve within
/// `MAX_EXTERNAL_TIMEOUT_S`, whatever becomes of this daemon.
fn expires(env: &Environment) -> bool {
    let timeout = env.other.get("fan_external_timeout_s");
    !env.use_external_fan_control
        || timeout
            .and_then(Value::as_u64)
            .is_some_and(|t| (1..=MAX_EXTERNAL_TIMEOUT_S).contains(&t))
}

/// What the board's own loop would command at `temp`, and never too little to
/// start the fan; `None` when unknown. `missing` stands in for a limit the
/// board does not report.
fn board_floor(env: Option<&Environment>, temp: Option<f64>, missing: f64) -> Option<f64> {
    let env = env?;
    let limit = |key: &str| {
        let v = env.other.get(key).and_then(Value::as_u64);
        v.map_or(missing, |v| v as f64)
    };
    Some(
        interpolate(&env.curve_points(), temp?)
            .max(limit("fan_min_drive_percent"))
            .max(limit("fan_cal_min_spin_percent")),
    )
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
            environment: None,
            writer: None,
            holding: false,
            expires: None,
            refusal: None,
            set_failed: false,
            landed: false,
            known_drives: BTreeSet::new(),
            prev_uptime: None,
            reboots_seen: 0,
            board_ok: None,
            firmware: None,
            failing: BTreeMap::new(),
        })
    }

    /// Kept only when `fan.mode = "drive"`.
    pub fn with_writer(mut self, writer: FanWriter) -> Daemon<'a> {
        self.writer = (self.cfg.fan.mode == FanMode::Drive).then_some(writer);
        self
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
        // One read can take 20 s, and systemd waits 60 s for a beat: beat after every request.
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
            self.known_drives.clear();
            self.drives_at = None;
            self.last_smart = None;
        } else if !self.smart.busy()
            && self
                .last_smart
                .is_none_or(|t| now.duration_since(t) >= self.intervals.smart)
        {
            self.last_smart = Some(now);
            if status.is_some() && self.writer.is_none() {
                match self.client.settings() {
                    Ok(s) => self.environment = Some(s.environment),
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

        if self.writer.is_some() {
            // Fresh every tick: a cached block could outlive the capability.
            self.environment = None;
            if status.is_some() {
                let r = self.client.settings();
                self.environment = self.note("settings", r).map(|s| s.environment);
            }
            self.expires = self.environment.as_ref().map(expires).or(self.expires);
            // Only said, not written: another host may own the fan.
            let stuck = (self.expires == Some(false)).then_some("no timeout");
            if news(&mut self.failing, "external control", stuck) {
                log(
                    3,
                    "external fan control is on with no timeout of 300 s or less, so the fan can stay at an old duty: set fan_external_timeout_s to 30 to 300, or run fan release",
                );
            }
            beat();
        }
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
            let fan = self.note("fan", r);
            tach_valid = fan.as_ref().and_then(|f| f.fan.tach_valid);
            // After a start, a refusal or a failed post the fan is not at our last target.
            if let (true, false, Some(f)) = (self.writer.is_some(), self.landed, &fan) {
                self.controller.running_at(f.pwm.percent);
            }
            beat();
        }
        // v1.0.0-rc reports neither limit; shadow mode still has a target there.
        let missing = if self.writer.is_some() { 100.0 } else { 0.0 };
        let floor = board_floor(self.environment.as_ref(), board_temp, missing);
        let readings: Vec<Reading> = self.drives.iter().map(|(_, r)| *r).collect();
        let cool = self.controller.curve().lowest_temp();
        let (mut target, mut mode) = if powered == Some(false) {
            (self.cfg.fan.min_percent, "unpowered")
        } else {
            (
                self.controller.step(smart::hottest(&readings, cool), floor),
                "shadow",
            )
        };
        let driving = self.drive(status.is_some(), powered, &mut target, beat);
        self.landed = driving == Some(true);
        if self.landed {
            mode = "drive";
        }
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
                driving,
                held_without_timeout: self.expires.map(|e| !e),
            },
        );
        self.page.set(&body);
        match &self.cfg.metrics.dir {
            Some(dir) => metrics::write(dir, self.name, &body),
            None => Ok(()),
        }
    }

    /// Whether a calibration owns the fan. `None` when the board does not say.
    fn calibrating(&mut self) -> Option<bool> {
        let r = self.client.calibration();
        match self.note("calibration", r)?.state.as_str() {
            "pending" | "running" => Some(true),
            "idle" | "done" | "aborted" | "error" => Some(false),
            _ => None,
        }
    }

    /// Post this round's duty. `None` in shadow mode, else whether the board
    /// took the computed target.
    fn drive(
        &mut self,
        board_up: bool,
        powered: Option<bool>,
        target: &mut u8,
        beat: &mut dyn FnMut(),
    ) -> Option<bool> {
        self.writer.as_ref()?;
        // Right before the post, because a sweep can start at any time.
        let calibrating = if board_up { self.calibrating() } else { None };
        beat();
        let writer = self.writer.as_ref()?;
        let refusal =
            drive_refusal(self.environment.as_ref(), self.intervals.board).or(match calibrating {
                Some(true) => Some("board is calibrating"),
                None => Some("calibration state unknown"),
                Some(false) => None,
            });
        if refusal != self.refusal {
            match refusal {
                Some(r) => log(4, &format!("fan drive refused: {r}")),
                None => log(6, "fan drive resumed"),
            }
            self.refusal = refusal;
        }
        let send = match (calibrating, refusal) {
            // A write would disturb the sweep; the board owns the fan meanwhile.
            (Some(true), _) => None,
            // It would also disturb a sweep we cannot see. Silence puts the board back on
            // its own curve, so write only where that is known not to happen.
            (None, _) => (self.holding && self.expires == Some(false)).then_some(100),
            // Never leave a lower duty behind on a board that may not expire it.
            (_, Some(_)) => self.holding.then_some(100),
            // Unpowered: stop posting and let the board's timeout take over.
            (_, None) => (powered != Some(false)).then_some(*target),
        };
        let Some(percent) = send else {
            return Some(false);
        };
        *target = percent;
        // Set before the reply: a lost one may still have landed.
        self.holding = true;
        let sent = writer.fan_set(percent);
        beat();
        match &sent {
            Ok(()) => {
                if self.set_failed {
                    log(6, "fan set recovered");
                }
                self.holding = refusal.is_none();
            }
            Err(e) if !self.set_failed => log(3, &format!("fan set failed: {e}")),
            Err(_) => {}
        }
        self.set_failed = sent.is_err();
        Some(sent.is_ok() && refusal.is_none())
    }

    /// Take over the smartctl round that ended. One asked for before a power off is dropped.
    fn take_round(&mut self, wait: Duration) {
        let Some(mut round) = self.smart.finished(wait) else {
            return;
        };
        if self.last_smart != Some(round.started) {
            return;
        }
        if self.writer.is_some() {
            // A drive that vanished while powered is unknown, not gone.
            let found = round.drives.iter().map(|(name, _)| name.clone());
            self.known_drives
                .extend(found.filter(|n| !self.cfg.smart.devices.contains(n)));
            for gone in &self.known_drives {
                if !round.drives.iter().any(|(n, _)| n == gone) {
                    round.drives.push((gone.clone(), Reading::Unknown));
                    round.failed.insert(gone.clone(), "no longer there".into());
                }
            }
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
    let writer = FanWriter::new(&cfg.tank.url, token, &cfg.tls).map_err(|e| e.to_string())?;
    let mut d = Daemon::new(name, cfg, client, intervals)?.with_writer(writer);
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
