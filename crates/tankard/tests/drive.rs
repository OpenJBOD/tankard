//! Drive mode against tank-mock: when the daemon may write, and what.
#![cfg(unix)]

mod common;
use common::{Rig, kill, logged, scrape, series};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tank_mock::Admin;
use tankard::{
    client::{FAST, FanWriter, Reader},
    config::{Config, TlsSection},
    daemon::{Daemon, Intervals},
};

const TIMEOUT: &str = "fan_external_timeout_s";
const CAL: &str = "fan_cal_min_spin_percent";

/// Everything drive mode needs, so each test breaks exactly one thing. One
/// drive at 30 C and a board at 31.5 C give a target of 42, the board's curve.
fn capable() -> Rig {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_external(true);
    r.mock.set_env(TIMEOUT, Some(json!(30)));
    r
}

fn set_mode(r: &Rig, mode: &str) {
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    std::fs::write(&r.cfg, format!("{text}mode = \"{mode}\"\n")).unwrap();
}

fn load(r: &Rig, mode: Option<&str>) -> Config {
    if let Some(m) = mode {
        set_mode(r, m);
    }
    Config::load(&r.cfg).unwrap()
}

/// A daemon handed a writer, at the real 10 s poll interval (`tick` never sleeps).
fn daemon<'a>(r: &Rig, cfg: &'a Config) -> Daemon<'a> {
    let url = r.mock.url();
    let tls = TlsSection::http();
    let reader = Reader::new(&url, "tok-a", &tls).unwrap();
    let writer = FanWriter::new(&url, "tok-a", &tls).unwrap();
    Daemon::new("a", cfg, reader, Intervals::default())
        .unwrap()
        .with_writer(writer)
}

fn tick(r: &Rig, d: &mut Daemon) -> String {
    tick_at(r, d, Instant::now())
}

fn tick_at(r: &Rig, d: &mut Daemon, now: Instant) -> String {
    d.tick(now, 100, &mut || ()).unwrap();
    std::fs::read_to_string(r.prom_file()).unwrap()
}

/// Tick at `now` until the smartctl round it starts shows in the metrics.
#[track_caller]
fn next_round(r: &Rig, d: &mut Daemon, now: Instant, arrived: impl Fn(&str) -> bool) -> String {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let t = tick_at(r, d, now);
        if arrived(&t) {
            return t;
        }
        assert!(Instant::now() < end, "the round never arrived: {t}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn sets(r: &Rig) -> Vec<u8> {
    r.mock
        .admin()
        .into_iter()
        .filter_map(|a| match a {
            Admin::FanSet { percent } => Some(percent),
            _ => None,
        })
        .collect()
}

/// The mode and duty the board reports for its fan.
fn board_fan(r: &Rig) -> (String, u8) {
    let reader = Reader::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let f = reader.fan().unwrap();
    (f.control.unwrap().mode, f.pwm.percent)
}

fn driving(t: &str) -> Option<String> {
    series(t, "tankard_fan_driving")
}

fn held(t: &str) -> Option<String> {
    series(t, "tankard_fan_held_without_timeout")
}

fn mode(t: &str, m: &str) -> bool {
    t.contains(&format!("tankard_fan_mode{{tank=\"a\",mode=\"{m}\"}} 1"))
}

#[track_caller]
fn assert_refused(r: &Rig) {
    let cfg = load(r, Some("drive"));
    let mut d = daemon(r, &cfg);
    for _ in 0..2 {
        let t = tick(r, &mut d);
        assert_eq!(driving(&t).as_deref(), Some("0"), "{t}");
        assert!(mode(&t, "shadow"), "{t}");
    }
    assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
}

/// The target one drive-mode tick posts.
#[track_caller]
fn posted(r: &Rig) -> u8 {
    let cfg = load(r, Some("drive"));
    let t = tick(r, &mut daemon(r, &cfg));
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    let s = sets(r);
    assert_eq!(s.len(), 1, "{s:?}");
    s[0]
}

#[test]
fn shadow_never_writes_to_a_capable_board() {
    for m in [None, Some("shadow")] {
        let r = capable();
        let cfg = load(&r, m);
        let mut d = daemon(&r, &cfg);
        for _ in 0..2 {
            let t = tick(&r, &mut d);
            assert!(mode(&t, "shadow"), "{t}");
            assert_eq!(driving(&t), None, "{t}");
        }
        assert!(r.mock.writes().is_empty(), "{m:?}: {:?}", r.mock.writes());
    }
}

#[test]
fn the_binary_is_shadow_by_default() {
    let r = capable();
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert!(mode(&t, "shadow"), "{t}");
    assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
}

#[test]
fn the_binary_drives_when_configured() {
    let r = capable();
    set_mode(&r, "drive");
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    assert_eq!(sets(&r), [42]);
}

#[test]
fn the_listener_serves_the_drive_metrics() {
    let r = capable();
    set_mode(&r, "drive");
    let (d, addr) = r.spawn_listening("");
    let (_, t) = scrape(addr);
    drop(d);
    assert!(mode(&t, "drive"), "{t}");
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    assert_eq!(held(&t).as_deref(), Some("0"), "{t}");
    assert_eq!(sets(&r), [42]);
}

#[test]
fn drive_posts_every_tick_and_nothing_else() {
    let r = capable();
    let before = r.mock.environment();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    for _ in 0..3 {
        let t = tick(&r, &mut d);
        assert!(mode(&t, "drive"), "{t}");
        assert_eq!(driving(&t).as_deref(), Some("1"));
    }
    assert_eq!(sets(&r), [42, 42, 42]);
    assert!(
        r.mock
            .writes()
            .iter()
            .all(|w| w.method == "POST" && w.path == "/api/fan/set")
    );
    assert_eq!(r.mock.environment(), before);
}

#[test]
fn drive_mode_feeds_the_watchdog_after_every_request() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    // The first tick also reads device_info, and so does the one after a reboot.
    for reboot in [false, false, true] {
        if reboot {
            r.mock.reboot();
        }
        let mut seen = r.mock.log().len();
        let mut beat = || {
            let log = r.mock.log();
            let since: Vec<_> = log[seen..].iter().map(|l| &l.path).collect();
            assert!(since.len() <= 1, "no beat between {since:?}");
            seen = log.len();
        };
        d.tick(Instant::now(), 100, &mut beat).unwrap();
        assert_eq!(seen, r.mock.log().len(), "no beat after the last request");
    }
    assert_eq!(sets(&r).len(), 3);

    // The longest silence is the wait for the next poll, then a read tried twice.
    let unit = include_str!("../../../contrib/systemd/tankard@.service");
    let watchdog = unit
        .lines()
        .find_map(|l| l.strip_prefix("WatchdogSec="))
        .unwrap();
    let watchdog = Duration::from_secs(watchdog.parse().unwrap());
    assert!(Intervals::default().board + 2 * FAST < watchdog);
}

#[test]
fn a_dropped_fan_post_is_never_sent_again() {
    let r = capable();
    let writer = FanWriter::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    r.mock.drop_next(1);
    writer.fan_set(60).unwrap_err();
    assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
    writer.fan_set(60).unwrap();
    assert_eq!(sets(&r), [60]);
}

#[test]
fn a_slow_smartctl_does_not_stop_the_posts() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    let t0 = Instant::now();
    tick_at(&r, &mut d, t0);
    r.slow_smartctl(4);
    for (i, secs) in (60..=120).step_by(10).enumerate() {
        let start = Instant::now();
        tick_at(&r, &mut d, t0 + Duration::from_secs(secs));
        assert!(start.elapsed() < Duration::from_secs(1), "at {secs} s");
        assert_eq!(sets(&r).len(), i + 2, "at {secs} s");
        assert_eq!(sets(&r).last(), Some(&42), "at {secs} s");
    }
    // Two rounds without a reading: still posting, at full.
    let t = tick_at(&r, &mut d, t0 + Duration::from_secs(121));
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    assert_eq!(sets(&r).last(), Some(&100));
}

#[test]
fn refuses_without_the_timeout_key() {
    let r = capable();
    r.mock.set_env(TIMEOUT, None);
    assert_refused(&r);
}

#[test]
fn refuses_a_timeout_under_three_ticks() {
    for short in [0, 10, 29] {
        let r = capable();
        r.mock.set_env(TIMEOUT, Some(json!(short)));
        assert_refused(&r);
    }
    let r = capable();
    r.mock.set_env(TIMEOUT, Some(json!(30)));
    assert_eq!(posted(&r), 42);
}

#[test]
fn refuses_a_timeout_over_300_seconds() {
    for long in [301, 86400] {
        let r = capable();
        r.mock.set_env(TIMEOUT, Some(json!(long)));
        assert_refused(&r);
    }
    let r = capable();
    r.mock.set_env(TIMEOUT, Some(json!(300)));
    assert_eq!(posted(&r), 42);
}

#[test]
fn refuses_a_timeout_that_is_not_whole_seconds() {
    for bad in [
        json!("60"),
        json!(60.5),
        json!(-60),
        json!(true),
        Value::Null,
    ] {
        let r = capable();
        r.mock.set_env(TIMEOUT, Some(bad));
        assert_refused(&r);
    }
}

#[test]
fn refuses_without_external_control() {
    let r = capable();
    r.mock.set_external(false);
    assert_refused(&r);
}

#[test]
fn refuses_without_a_stored_calibration() {
    for bad in [None, Some(json!(0)), Some(json!(101)), Some(json!("15"))] {
        let r = capable();
        r.mock.set_env(CAL, bad);
        assert_refused(&r);
    }
}

#[test]
fn refuses_when_settings_are_unreadable() {
    let r = capable();
    r.mock.set_settings_fail(true);
    assert_refused(&r);
}

#[test]
fn a_calibrating_board_gets_no_writes() {
    for state in ["pending", "running"] {
        let r = capable();
        r.mock.set_calibration(state);
        assert_refused(&r);
    }
    for state in ["done", "aborted", "error"] {
        let r = capable();
        r.mock.set_calibration(state);
        assert_eq!(posted(&r), 42, "{state}");
    }

    // Not even the hand-back after driving.
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    r.mock.set_calibration("running");
    r.mock.set_env(TIMEOUT, None);
    tick(&r, &mut d);
    assert_eq!(sets(&r), [42]);
    r.mock.set_calibration("done");
    tick(&r, &mut d);
    assert_eq!(sets(&r), [42, 100]);
}

#[test]
fn a_failed_fan_read_does_not_hide_a_calibration() {
    let r = capable();
    r.mock.set_calibration("running");
    r.mock.set_fan_fail(true);
    assert_refused(&r);

    // The controller is unreadable and no sweep runs: the drives still need air.
    let r = capable();
    r.mock.set_fan_fail(true);
    assert_eq!(posted(&r), 42);
}

#[test]
fn an_unknown_calibration_state_gets_no_writes() {
    type Break = fn(&Rig, bool);
    let breaks: [(&str, Break); 3] = [
        ("read fails", |r, on| r.mock.set_calibration_fail(on)),
        ("new state", |r, on| {
            r.mock.set_calibration(if on { "paused" } else { "idle" })
        }),
        ("every read fails", |r, on| r.mock.set_fail500(on)),
    ];
    for (name, set) in breaks {
        let r = capable();
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        set(&r, true);
        tick(&r, &mut d);
        set(&r, false);
        tick(&r, &mut d);
        set(&r, true);
        // Also after driving, when the board's timeout hands the fan back.
        let t = tick(&r, &mut d);
        assert_eq!(driving(&t).as_deref(), Some("0"), "{name}: {t}");
        assert_eq!(r.mock.writes().len(), 1, "{name}");
        set(&r, false);
        let t = tick(&r, &mut d);
        assert_eq!(driving(&t).as_deref(), Some("1"), "{name}: {t}");
    }
}

#[test]
fn an_unknown_calibration_state_does_not_leave_a_duty_that_never_expires() {
    for timeout in [None, Some(json!(0)), Some(json!(301))] {
        let r = capable();
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        tick(&r, &mut d);
        r.mock.set_env(TIMEOUT, timeout.clone());
        r.mock.set_calibration_fail(true);
        tick(&r, &mut d);
        assert_eq!(sets(&r), [42, 100], "{timeout:?}");
    }
}

#[test]
fn never_quieter_than_the_board_curve() {
    // Own curve gives 20 at 30 C; the board's curve at 31.5 C gives 41.5.
    assert_eq!(posted(&capable()), 42);
}

#[test]
fn never_below_the_board_min_drive() {
    let r = capable();
    r.mock.set_env("fan_min_drive_percent", Some(json!(55)));
    assert_eq!(posted(&r), 55);
}

#[test]
fn never_below_the_calibrated_minimum_spin() {
    let r = capable();
    r.mock.set_env(CAL, Some(json!(60)));
    assert_eq!(posted(&r), 60);
}

#[test]
fn never_below_min_percent_and_never_above_100() {
    let flat = |pct: u8| json!([{"temperature": 20.0, "fan_percent": pct}, {"temperature": 90.0, "fan_percent": pct}]);
    // Raised above the 20 the own curve gives at 30 C, so only min_percent holds it.
    let r = capable();
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    std::fs::write(&r.cfg, text.replace("min_percent = 20", "min_percent = 35")).unwrap();
    r.mock.set_env("fan_curve", Some(flat(0)));
    assert_eq!(posted(&r), 35);
    let r = capable();
    r.mock.set_env("fan_curve", Some(flat(250)));
    assert_eq!(posted(&r), 100);
}

#[test]
fn an_unknown_drive_posts_full() {
    let r = capable();
    r.drive("ata-D2", None);
    assert_eq!(posted(&r), 100);
}

#[test]
fn a_board_temperature_with_no_source_is_unknown() {
    // The board then sends 0.0, which would pass for a cold board.
    for m in ["shadow", "drive"] {
        let r = capable();
        let cfg = load(&r, Some(m));
        let mut d = daemon(&r, &cfg);
        let target = |t: &str| series(t, "tankard_fan_target_percent");
        assert_eq!(target(&tick(&r, &mut d)).as_deref(), Some("42"), "{m}");
        r.mock.set_temp_source("none");
        assert_eq!(target(&tick(&r, &mut d)).as_deref(), Some("100"), "{m}");
        let want: &[u8] = if m == "drive" { &[42, 100] } else { &[] };
        assert_eq!(sets(&r), want, "{m}");
    }
}

#[test]
fn an_unknown_min_drive_posts_full() {
    let r = capable();
    r.mock.set_env("fan_min_drive_percent", None);
    assert_eq!(posted(&r), 100);
}

#[test]
fn a_vanished_drive_posts_full_until_the_shelf_is_power_cycled() {
    // The second drive is readable in one case and never was in the other.
    for reading in [Some(Rig::temp_json(30)), None] {
        let r = capable();
        r.drive("ata-D2", reading.as_deref());
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        let t0 = Instant::now();
        tick_at(&r, &mut d, t0);
        std::fs::remove_file(r.byid.join("ata-D2")).unwrap();
        r.drive("ata-D1", Some(&Rig::temp_json(31)));
        let t = next_round(&r, &mut d, t0 + Duration::from_secs(60), |t| {
            t.contains("tankard_drive_temp_celsius{tank=\"a\",device=\"ata-D1\"} 31")
        });
        assert_eq!(sets(&r).last(), Some(&100), "{t}");
        assert!(t.contains("tankard_drive_read_ok{tank=\"a\",device=\"ata-D2\"} 0"));
        r.mock.set_powered(false);
        tick_at(&r, &mut d, t0 + Duration::from_secs(70));
        r.mock.set_powered(true);
        let t = tick_at(&r, &mut d, t0 + Duration::from_secs(80));
        assert!(t.contains("ata-D1") && !t.contains("ata-D2"), "{t}");
    }
}

#[test]
fn a_pattern_with_no_match_is_forgotten_once_drives_appear() {
    let r = capable();
    std::fs::remove_file(r.byid.join("ata-D1")).unwrap();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    let t0 = Instant::now();
    tick_at(&r, &mut d, t0);
    assert_eq!(sets(&r), [100]);
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let t = next_round(&r, &mut d, t0 + Duration::from_secs(60), |t| {
        t.contains("tankard_drive_temp_celsius")
    });
    assert!(!t.contains("ata-*"), "{t}");
    assert_eq!(sets(&r).last(), Some(&95), "ramps down from 100");
}

#[test]
fn an_unpowered_shelf_gets_no_writes() {
    let r = capable();
    r.mock.set_powered(false);
    let cfg = load(&r, Some("drive"));
    let t = tick(&r, &mut daemon(&r, &cfg));
    assert!(mode(&t, "unpowered"), "{t}");
    assert_eq!(driving(&t).as_deref(), Some("0"));
    assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
}

#[test]
fn a_hot_drive_gets_full_from_the_first_post_after_a_power_cycle() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    let t0 = Instant::now();
    tick_at(&r, &mut d, t0);
    r.mock.set_powered(false);
    for secs in [10, 20] {
        let t = tick_at(&r, &mut d, t0 + Duration::from_secs(secs));
        assert!(mode(&t, "unpowered"), "{t}");
        assert_eq!(driving(&t).as_deref(), Some("0"), "{t}");
    }
    assert_eq!(sets(&r), [42], "no post while off");
    r.drive("ata-D1", Some(&Rig::temp_json(50)));
    r.mock.set_powered(true);
    // Well inside the 60 s smartctl interval: the reading from before is not reused.
    let now = t0 + Duration::from_secs(30);
    let t = next_round(&r, &mut d, now, |t| {
        t.contains("tankard_drive_temp_celsius{tank=\"a\",device=\"ata-D1\"} 50")
    });
    assert!(mode(&t, "drive"), "{t}");
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    let after = sets(&r).split_off(1);
    assert!(
        !after.is_empty() && after.iter().all(|p| *p == 100),
        "{after:?}"
    );
    assert_eq!(board_fan(&r), ("external".to_owned(), 100));
}

#[test]
fn a_board_reboot_is_driven_again_on_the_next_answer() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    r.mock.set_drop(true);
    let t = tick(&r, &mut d);
    assert_eq!(driving(&t).as_deref(), Some("0"), "{t}");
    r.mock.reboot();
    r.mock.set_drop(false);
    assert_eq!(board_fan(&r).0, "external-expired", "the last set is gone");
    let t = tick(&r, &mut d);
    assert_eq!(driving(&t).as_deref(), Some("1"), "{t}");
    assert_eq!(
        series(&t, "tankard_board_reboots_seen_total").as_deref(),
        Some("1"),
        "{t}"
    );
    assert_eq!(
        sets(&r),
        [42, 42],
        "starts from the duty the rebooted board reports"
    );
    assert_eq!(board_fan(&r), ("external".to_owned(), 42));
}

#[test]
fn a_stopped_daemon_leaves_the_fan_to_the_board_timeout() {
    let r = capable();
    set_mode(&r, "drive");
    let mut d = r.spawn_daemon();
    r.wait_prom(15, |t| driving(t).as_deref() == Some("1"));
    // What systemd sends on a stop.
    let term = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill -s TERM {}", d.id())])
        .status()
        .unwrap();
    assert!(term.success());
    d.wait().unwrap();
    assert_eq!(board_fan(&r), ("external".to_owned(), 42));
    // Not 30 s, so the test need not wait that long.
    r.mock.set_env(TIMEOUT, Some(json!(1)));
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(board_fan(&r), ("external-expired".to_owned(), 40));
    assert_eq!(r.mock.writes().len(), 1, "a stop writes nothing");
}

#[test]
fn losing_the_capability_leaves_the_fan_at_full() {
    type Toggle = fn(&Rig, bool);
    let losses: [(&str, Toggle); 6] = [
        ("key gone", |r, lost| {
            r.mock.set_env(TIMEOUT, (!lost).then(|| json!(30)))
        }),
        ("timeout short", |r, lost| {
            r.mock
                .set_env(TIMEOUT, Some(json!(if lost { 5 } else { 30 })))
        }),
        ("timeout long", |r, lost| {
            r.mock
                .set_env(TIMEOUT, Some(json!(if lost { 301 } else { 30 })))
        }),
        ("external off", |r, lost| r.mock.set_external(!lost)),
        ("calibration gone", |r, lost| {
            r.mock.set_env(CAL, Some(json!(if lost { 0 } else { 15 })))
        }),
        ("settings unreadable", |r, lost| {
            r.mock.set_settings_fail(lost)
        }),
    ];
    for (name, toggle) in losses {
        let r = capable();
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        tick(&r, &mut d);
        toggle(&r, true);
        let t = tick(&r, &mut d);
        assert_eq!(sets(&r), [42, 100], "{name}");
        assert_eq!(driving(&t).as_deref(), Some("0"), "{name}");
        assert!(mode(&t, "shadow"), "{name}: {t}");
        tick(&r, &mut d);
        assert_eq!(sets(&r), [42, 100], "{name}: one hand-back only");
        toggle(&r, false);
        let t = tick(&r, &mut d);
        assert_eq!(driving(&t).as_deref(), Some("1"), "{name}: {t}");
        // With external control off the board has already gone back to its own 40%.
        let next = if name == "external off" { 42 } else { 95 };
        assert_eq!(
            sets(&r),
            [42, 100, next],
            "{name}: steps from the real duty"
        );
    }
}

#[test]
fn a_restart_onto_a_held_duty_is_reported_and_not_written() {
    // What a daemon leaves behind when the timeout goes away while it is down.
    let r = capable();
    set_mode(&r, "drive");
    FanWriter::new(&r.mock.url(), "tok-a", &TlsSection::http())
        .unwrap()
        .fan_set(25)
        .unwrap();
    r.mock.set_env(TIMEOUT, Some(json!(0)));
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    let log = logged(d);
    assert_eq!(held(&t).as_deref(), Some("1"), "{t}");
    assert_eq!(driving(&t).as_deref(), Some("0"), "{t}");
    let errors: Vec<_> = log.lines().filter(|l| l.starts_with("<3>")).collect();
    assert_eq!(errors.len(), 1, "{log}");
    assert!(
        errors[0].contains("the fan can stay at an old duty"),
        "{log}"
    );
    assert_eq!(sets(&r), [25], "nothing but the write before the start");
}

#[test]
fn a_duty_held_without_a_timeout_shows_in_the_metrics() {
    for (timeout, external, want) in [
        (Some(json!(30)), true, "0"),
        (Some(json!(300)), true, "0"),
        (Some(json!(301)), true, "1"),
        (Some(json!(0)), true, "1"),
        (None, true, "1"),
        (None, false, "0"),
    ] {
        let r = capable();
        r.mock.set_env(TIMEOUT, timeout.clone());
        r.mock.set_external(external);
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        assert_eq!(
            held(&tick(&r, &mut d)).as_deref(),
            Some(want),
            "{timeout:?}"
        );
        // A failed settings read keeps the last answer, so the alert does not flap.
        r.mock.set_settings_fail(true);
        assert_eq!(
            held(&tick(&r, &mut d)).as_deref(),
            Some(want),
            "{timeout:?}"
        );
    }
    let r = capable();
    let cfg = load(&r, None);
    assert_eq!(held(&tick(&r, &mut daemon(&r, &cfg))), None, "shadow mode");
}

#[test]
fn a_failed_set_is_not_driving_and_is_retried() {
    // An HTTP error, and a 200 that reports an error.
    for code in [500, 200] {
        let r = capable();
        r.mock.set_fan_set_fail(Some(code));
        let cfg = load(&r, Some("drive"));
        let mut d = daemon(&r, &cfg);
        for _ in 0..2 {
            let t = tick(&r, &mut d);
            assert_eq!(driving(&t).as_deref(), Some("0"), "{code}: {t}");
            assert!(mode(&t, "shadow"), "{code}: {t}");
        }
        assert_eq!(r.mock.writes().len(), 2, "{code}");
        r.mock.set_fan_set_fail(None);
        let t = tick(&r, &mut d);
        assert_eq!(driving(&t).as_deref(), Some("1"), "{code}: {t}");
        assert_eq!(sets(&r), [42]);
    }
}

#[test]
fn a_failed_hand_back_is_retried_until_it_lands() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    r.mock.set_env(TIMEOUT, None);
    r.mock.set_fan_set_fail(Some(500));
    tick(&r, &mut d);
    tick(&r, &mut d);
    assert_eq!(r.mock.writes().len(), 3);
    r.mock.set_fan_set_fail(None);
    tick(&r, &mut d);
    tick(&r, &mut d);
    assert_eq!(sets(&r), [42, 100]);
    assert_eq!(r.mock.writes().len(), 4);
}

#[test]
fn a_post_with_no_good_reply_still_gets_a_hand_back() {
    let r = capable();
    r.mock.set_fan_set_fail(Some(500));
    let cfg = load(&r, Some("drive"));
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    r.mock.set_fan_set_fail(None);
    r.mock.set_env(TIMEOUT, None);
    tick(&r, &mut d);
    assert_eq!(sets(&r), [100]);
}

#[test]
fn the_mock_expires_a_silent_host() {
    let r = capable();
    r.mock.set_env(TIMEOUT, Some(json!(1)));
    let writer = FanWriter::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let fan = || board_fan(&r);
    let expired = ("external-expired".to_owned(), 40);
    let held = ("external".to_owned(), 60);
    assert_eq!(fan(), expired, "no set since boot");
    writer.fan_set(60).unwrap();
    assert_eq!(fan(), held);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(fan(), expired);
    writer.fan_set(60).unwrap();
    assert_eq!(fan(), held);
    r.mock.reboot();
    assert_eq!(fan(), expired, "a reboot forgets the last set");
    r.mock.set_env(TIMEOUT, Some(json!(0)));
    assert_eq!(fan().0, "external", "0 never expires");
}

#[test]
fn a_start_onto_a_fast_fan_steps_down() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let writer = FanWriter::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    writer.fan_set(100).unwrap();
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    tick(&r, &mut d);
    assert_eq!(sets(&r), [100, 95, 90]);
}

#[test]
fn failed_posts_do_not_add_up_to_a_sudden_drop() {
    let r = capable();
    let cfg = load(&r, Some("drive"));
    let writer = FanWriter::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    writer.fan_set(100).unwrap();
    let mut d = daemon(&r, &cfg);
    tick(&r, &mut d);
    r.mock.set_fan_set_fail(Some(500));
    for _ in 0..4 {
        tick(&r, &mut d);
    }
    r.mock.set_fan_set_fail(None);
    tick(&r, &mut d);
    assert_eq!(sets(&r), [100, 95, 90]);
}
