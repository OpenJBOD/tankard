//! The daemon against tank-mock.
#![cfg(unix)]

mod common;
use common::{Rig, kill, series};
use std::os::unix::net::UnixDatagram;
use std::time::{Duration, Instant};
use tankard::{
    client::Reader,
    config::{Config, TlsSection},
    daemon::{Daemon, Intervals},
};

fn up(t: &str) -> bool {
    series(t, "tankard_up").is_some()
}

#[test]
fn minimal_config_runs_the_daemon_and_refuses_power_off() {
    let r = Rig::minimal("m", "tok-m");
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert!(r.mock.writes().is_empty());
    let before = r.mock.log().len();
    let (code, _, err) = r.run(&["power", "off"]);
    assert_eq!(code, 3, "{err}");
    assert_eq!(r.mock.log().len(), before, "board contacted");
    assert!(r.mock.powered());
}

#[test]
fn metrics_shadow_and_zero_writes() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.drive("ata-D2", Some(Rig::STANDBY));
    r.drive("ata-D1-part1", None);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert!(series(&t, "tankard_last_poll_timestamp_seconds").is_some());
    assert_eq!(series(&t, "openjbod_powered").as_deref(), Some("1"));
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("42")
    );
    assert!(
        t.contains("tankard_drive_standby{tank=\"a\",device=\"ata-D2\"} 1"),
        "{t}"
    );
    assert!(t.contains("tankard_drive_temp_celsius{tank=\"a\",device=\"ata-D1\"} 30"));
    assert!(t.contains("tankard_fan_mode{tank=\"a\",mode=\"shadow\"} 1"));
    assert!(!t.contains("part1"), "partitions are not read");
    assert!(
        t.lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .all(|l| l.contains("tank=\"a\""))
    );
    assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
    let calls = std::fs::read_to_string(r.dir.join("calls.log")).unwrap();
    assert!(
        calls
            .lines()
            .all(|l| l.starts_with("--json -n standby -A ")),
        "{calls}"
    );
    assert!(!r.prom.join(".tankard-a.prom.tmp").exists());
}

#[test]
fn tach_valid_comes_from_the_fan_endpoint() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_tach_valid(false);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("openjbod_fan_tach_valid"));
    kill(d);
    assert_eq!(series(&t, "openjbod_fan_tach_valid").as_deref(), Some("0"));
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert!(r.mock.writes().is_empty());
}

#[test]
fn fan_endpoint_failure_omits_tach_valid_only() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_fan_fail(true);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert!(!t.contains("openjbod_fan_tach_valid"), "{t}");
    assert!(t.contains("tankard_fan_target_percent"));
    assert!(r.mock.writes().is_empty());
}

#[test]
fn firmware_info_is_exported() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("openjbod_info"));
    kill(d);
    assert!(
        t.contains(
            "openjbod_info{tank=\"a\",firmware_version=\"1.0.0\",build=\"1.0.0 (abc1234)\"} 1"
        ),
        "{t}"
    );
}

#[test]
fn info_failure_omits_the_gauge_only() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_info_fail(true);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert!(!t.contains("openjbod_info"), "{t}");
}

#[test]
fn unknown_drive_goes_hot() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.drive("ata-D2", None);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
    assert!(t.contains("tankard_drive_read_ok{tank=\"a\",device=\"ata-D2\"} 0"));
}

#[test]
fn unknown_power_state_is_not_unpowered() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", None);
    r.mock.set_power_state("sleeping");
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(d);
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
    assert!(!t.contains("mode=\"unpowered\""), "{t}");
}

#[test]
fn board_down_is_up_zero_and_hot() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_drop(true);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, up);
    kill(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("0"));
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
}

#[test]
fn a_board_temperature_with_no_source_is_unknown() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-A1", Some(&Rig::temp_json(30)));
    r.mock.set_temp_source("none");
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_drive_temp_celsius{"));
    kill(d);
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
}

#[test]
fn two_instances_do_not_interfere() {
    let a = Rig::new("a", "tok-a");
    let b = Rig::new("b", "tok-b");
    a.drive("ata-A1", Some(&Rig::temp_json(30)));
    b.drive("ata-B1", Some(&Rig::temp_json(48)));
    b.mock.set_board_temp(45.0);
    b.mock.set_powered(false);
    let (da, db) = (a.spawn_daemon(), b.spawn_daemon());
    let ta = a.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    let tb = b.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    kill(da);
    kill(db);
    for (t, name) in [(&ta, "a"), (&tb, "b")] {
        assert!(
            t.lines()
                .filter(|l| !l.starts_with('#') && !l.is_empty())
                .all(|l| l.contains(&format!("tank=\"{name}\""))),
            "{t}"
        );
    }
    assert_eq!(series(&ta, "openjbod_powered").as_deref(), Some("1"));
    assert_eq!(series(&tb, "openjbod_powered").as_deref(), Some("0"));
    assert!(ta.contains("ata-A1") && !ta.contains("ata-B1"));
    assert_ne!(a.prom_file(), b.prom_file());
    for r in [&a, &b] {
        assert!(!r.mock.log().is_empty());
        assert!(
            r.mock
                .log()
                .iter()
                .all(|l| l.authorized && l.method == "GET")
        );
    }
}

#[test]
fn reboot_is_counted() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let cfg = Config::load(&r.cfg).unwrap();
    let client = Reader::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let iv = Intervals {
        board: Duration::from_millis(10),
        smart: Duration::from_millis(10),
    };
    let mut d = Daemon::new("a", &cfg, client, iv).unwrap();
    let mut beats = 0;
    d.tick(Instant::now(), 100, &mut || beats += 1).unwrap();
    assert_eq!(
        beats, 5,
        "one after status, device_info, settings, smartctl and temp"
    );
    r.mock.reboot();
    d.tick(Instant::now(), 110, &mut || beats += 1).unwrap();
    let t = std::fs::read_to_string(r.prom_file()).unwrap();
    assert_eq!(
        series(&t, "tankard_board_reboots_seen_total").as_deref(),
        Some("1"),
        "{t}"
    );
    assert!(r.mock.writes().is_empty());
}

#[test]
fn reboot_is_counted_while_unpowered() {
    let r = Rig::new("a", "tok-a");
    r.mock.set_powered(false);
    let cfg = Config::load(&r.cfg).unwrap();
    let client = Reader::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let iv = Intervals {
        board: Duration::from_millis(10),
        smart: Duration::from_millis(10),
    };
    let mut d = Daemon::new("a", &cfg, client, iv).unwrap();
    d.tick(Instant::now(), 100, &mut || ()).unwrap();
    r.mock.reboot();
    d.tick(Instant::now(), 110, &mut || ()).unwrap();
    let t = std::fs::read_to_string(r.prom_file()).unwrap();
    assert!(
        t.contains("tankard_fan_mode{tank=\"a\",mode=\"unpowered\"} 1"),
        "{t}"
    );
    assert_eq!(
        series(&t, "tankard_board_reboots_seen_total").as_deref(),
        Some("1")
    );
}

#[test]
fn sd_notify_ready_and_watchdog_from_the_binary() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let rx = UnixDatagram::bind(&r.notify).unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let d = r
        .command(&["run"])
        .env("NOTIFY_SOCKET", &r.notify)
        .spawn()
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    while !(got.contains(&"READY=1".to_owned()) && got.contains(&"WATCHDOG=1".to_owned())) {
        let n = rx.recv(&mut buf).expect("notify datagram");
        got.push(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    kill(d);
}

#[test]
fn unwritable_metrics_dir_exits_before_ready() {
    let r = Rig::new("a", "tok-a");
    std::fs::remove_dir(&r.prom).unwrap();
    let rx = UnixDatagram::bind(&r.notify).unwrap();
    rx.set_nonblocking(true).unwrap();
    let mut d = r
        .command(&["run"])
        .env("NOTIFY_SOCKET", &r.notify)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while d.try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let exit = d.try_wait().unwrap();
    let log = logged(d);
    assert_eq!(exit.and_then(|e| e.code()), Some(1), "{log}");
    assert!(log.contains(r.prom.to_str().unwrap()), "{log}");
    assert!(rx.recv(&mut [0u8; 64]).is_err(), "notified before exit");
    assert!(r.mock.log().is_empty(), "board contacted");
}

#[test]
fn slow_smartctl_holds_up_neither_ready_nor_watchdog() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.slow_smartctl(20);
    let cfg = std::fs::read_to_string(&r.cfg).unwrap();
    std::fs::write(
        &r.cfg,
        cfg.replace("\ntimeout_secs = 5", "\ntimeout_secs = 30"),
    )
    .unwrap();
    let rx = UnixDatagram::bind(&r.notify).unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
    let start = Instant::now();
    let d = r
        .command(&["run"])
        .env("NOTIFY_SOCKET", &r.notify)
        .spawn()
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    // Six beats in the first round, so the seventh belongs to the second.
    while got.len() < 8 {
        let Ok(n) = rx.recv(&mut buf) else { break };
        got.push(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    let took = start.elapsed();
    let t = std::fs::read_to_string(r.prom_file()).unwrap_or_default();
    kill(d);
    assert_eq!(got.len(), 8, "{got:?}");
    assert_eq!(got[0], "READY=1");
    assert!(got[1..].iter().all(|m| m == "WATCHDOG=1"), "{got:?}");
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
}

#[test]
fn missing_smartctl_is_one_log_line() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", None);
    r.drive("ata-D2", None);
    std::fs::remove_file(r.dir.join("smartctl")).unwrap();
    let d = r.spawn_daemon();
    r.wait_prom(15, |t| t.contains("tankard_drive_read_ok"));
    let log = logged(d);
    let lines: Vec<_> = log.lines().filter(|l| l.contains("smartctl")).collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(
        lines[0].contains("drive read failed: ata-D1, ata-D2: cannot run "),
        "{log}"
    );
}

#[test]
fn polls_keep_going_and_old_drive_temperatures_are_unknown() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let cfg = Config::load(&r.cfg).unwrap();
    let client = Reader::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let mut d = Daemon::new("a", &cfg, client, Intervals::default()).unwrap();
    let t0 = Instant::now();
    let mut tick = |secs: u64| {
        let start = Instant::now();
        d.tick(t0 + Duration::from_secs(secs), secs, &mut || ())
            .unwrap();
        let t = std::fs::read_to_string(r.prom_file()).unwrap();
        (t, start.elapsed())
    };
    let target = |t: &str| series(t, "tankard_fan_target_percent").unwrap();
    assert_eq!(target(&tick(0).0), "42");
    r.slow_smartctl(4);
    for secs in [60, 70, 120] {
        let (t, took) = tick(secs);
        assert_eq!(target(&t), "42", "at {secs} s");
        assert!(took < Duration::from_secs(1), "at {secs} s took {took:?}");
    }
    let (t, _) = tick(121);
    assert_eq!(target(&t), "100");
    assert_eq!(series(&t, "tankard_drive_read_ok").as_deref(), Some("0"));
    assert!(!t.contains("tankard_drive_temp_celsius"), "{t}");
    // Settings are read once per round asked for: at 0 and 60, not again while that one runs.
    let log = r.mock.log();
    assert_eq!(log.iter().filter(|l| l.path == "/api/settings").count(), 2);
    let end = Instant::now() + Duration::from_secs(15);
    while series(&tick(122).0, "tankard_drive_temp_celsius").is_none() {
        assert!(Instant::now() < end, "the slow round never arrived");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_round_from_before_a_power_off_is_dropped() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.slow_smartctl(1);
    let cfg = Config::load(&r.cfg).unwrap();
    let client = Reader::new(&r.mock.url(), "tok-a", &TlsSection::http()).unwrap();
    let iv = Intervals {
        board: Duration::from_millis(10),
        ..Intervals::default()
    };
    let mut d = Daemon::new("a", &cfg, client, iv).unwrap();
    let t0 = Instant::now();
    d.tick(t0, 0, &mut || ()).unwrap();
    r.mock.set_powered(false);
    d.tick(t0 + Duration::from_secs(10), 10, &mut || ())
        .unwrap();
    std::thread::sleep(Duration::from_secs(3));
    r.mock.set_powered(true);
    d.tick(t0 + Duration::from_secs(20), 20, &mut || ())
        .unwrap();
    let t = std::fs::read_to_string(r.prom_file()).unwrap();
    assert!(!t.contains("tankard_drive"), "{t}");
    assert_eq!(
        series(&t, "tankard_fan_target_percent").as_deref(),
        Some("100")
    );
}

/// Stop the daemon and return what it logged.
fn logged(mut d: std::process::Child) -> String {
    let _ = d.kill();
    let o = d.wait_with_output().unwrap();
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn v1_0_0_rc_has_fan_gauges_without_tach_valid() {
    let opts = tank_mock::Options {
        v1_0_0_rc: true,
        ..Default::default()
    };
    let r = Rig::with("a", "tok-a", opts, "");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    let log = logged(d);
    assert_eq!(series(&t, "openjbod_fan_valid").as_deref(), Some("1"));
    assert_eq!(series(&t, "openjbod_fan_rpm").as_deref(), Some("1200"));
    assert!(!t.contains("openjbod_fan_tach_valid"), "{t}");
    assert!(t.contains("build=\"1.0.0 (9091a1e)\""), "{t}");
    assert!(!log.contains("read failed"), "{log}");
}

#[test]
fn unreadable_fan_controller_exports_only_fan_valid() {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r.mock.set_fan_valid(false);
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, |t| t.contains("tankard_fan_target_percent"));
    let log = logged(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("1"));
    assert_eq!(series(&t, "openjbod_fan_valid").as_deref(), Some("0"));
    for gone in ["rpm", "percent", "fault", "tach_valid"] {
        assert!(!t.contains(&format!("openjbod_fan_{gone}{{")), "{t}");
    }
    assert!(
        log.contains("GET /api/fan: HTTP 500: Failed to read fan controller"),
        "{log}"
    );
}

#[test]
fn daemon_names_a_rejected_token() {
    let r = Rig::new("a", "tok-a");
    std::fs::write(r.cred.join("token"), "wrong\n").unwrap();
    let d = r.spawn_daemon();
    let t = r.wait_prom(15, up);
    let log = logged(d);
    assert_eq!(series(&t, "tankard_up").as_deref(), Some("0"));
    assert!(
        log.contains("HTTP 401: token rejected, or firmware older than 1.0"),
        "{log}"
    );
    assert!(!log.contains("unreachable"), "{log}");
}
