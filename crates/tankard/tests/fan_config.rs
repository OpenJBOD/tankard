//! `fan diff` and `fan apply`: the real binary against tank-mock.
#![cfg(unix)]

mod common;
use common::Rig;
use serde_json::{Map, Value, json};
use std::io::{BufReader, Cursor, Read};
use std::process::Stdio;
use tank_mock::{AfterPost, Options};
use tankard::board_fan::BoardFan;
use tankard::cli::{Consent, fan_apply};
use tankard::client::Client;
use tankard::config::Config;

const CURVE: &str =
    "fan_curve = [[25.0, 30.0], [35.0, 40.0], [40.0, 55.0], [45.0, 75.0], [50.0, 100.0]]";

fn rig(lines: &str) -> Rig {
    let r = Rig::new("a", "tok-a");
    r.declare(lines);
    r
}

fn old_firmware(lines: &str) -> Rig {
    let opts = Options {
        no_external_timeout: true,
        ..Options::default()
    };
    let r = Rig::with("a", "tok-a", opts, "");
    r.declare(lines);
    r
}

fn map(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

/// The `environment` blocks posted so far.
fn posts(r: &Rig) -> Vec<Map<String, Value>> {
    r.mock
        .writes()
        .iter()
        .map(|w| {
            assert_eq!(
                (w.method.as_str(), w.path.as_str()),
                ("POST", "/api/settings")
            );
            let body = map(serde_json::from_str(&w.body).unwrap());
            assert_eq!(body.len(), 1, "{body:?}");
            map(body["environment"].clone())
        })
        .collect()
}

fn curve(first: u8) -> Value {
    json!([
        {"temperature": 20.0, "fan_percent": first},
        {"temperature": 40.0, "fan_percent": 50},
        {"temperature": 60.0, "fan_percent": 70},
        {"temperature": 80.0, "fan_percent": 90},
        {"temperature": 100.0, "fan_percent": 100}
    ])
}

#[test]
fn apply_writes_the_difference_and_reads_it_back() {
    for r in [
        rig(&format!(
            "{CURVE}\nfan_hysteresis_percent = 5\nfan_update_interval_ms = 2000"
        )),
        old_firmware(&format!(
            "{CURVE}\nfan_hysteresis_percent = 5\nfan_update_interval_ms = 2000"
        )),
    ] {
        r.mock
            .set_env("field_from_newer_firmware", Some(json!({"x": [1, 2]})));
        let before = r.mock.environment();
        let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
        assert_eq!(code, 0, "{out}{err}");
        assert_eq!(err, "");

        let new_curve = json!([
            {"temperature": 25.0, "fan_percent": 30},
            {"temperature": 35.0, "fan_percent": 40},
            {"temperature": 40.0, "fan_percent": 55},
            {"temperature": 45.0, "fan_percent": 75},
            {"temperature": 50.0, "fan_percent": 100}
        ]);
        // fan_hysteresis_percent is declared but matches, so it is not sent.
        let sent = map(json!({"fan_curve": new_curve, "fan_update_interval_ms": 2000}));
        assert_eq!(posts(&r), std::slice::from_ref(&sent));
        let mut want = before;
        want.extend(sent);
        assert_eq!(r.mock.environment(), want);

        assert!(
            out.contains("fan_update_interval_ms: 5000 -> 2000"),
            "{out}"
        );
        assert!(
            out.contains("the fan will slow down from 40% to about 37%"),
            "{out}"
        );
        assert!(out.contains("applied and read back"), "{out}");
        assert!(out.contains("1200 rpm, calibrated top 1490 rpm"), "{out}");

        let (code, out, _) = r.run(&["fan", "apply", "--yes"]);
        assert_eq!(code, 0);
        assert!(out.contains("nothing sent"), "{out}");
        assert_eq!(r.run(&["fan", "diff"]).0, 0);
        assert_eq!(posts(&r).len(), 1);
    }
}

#[test]
fn the_printed_old_values_undo_the_change() {
    let lines = format!("{CURVE}\nfan_hysteresis_percent = 5\nprimary_temp_source = 1");
    let r = rig(&lines);
    r.mock.set_header_temp(Some(33.0));
    let before = r.mock.environment();
    let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0, "{err}");
    let table: String = out
        .lines()
        .skip_while(|l| *l != "[tank.environment]")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .map(|l| format!("{l}\n"))
        .collect();
    let old: BoardFan = toml::from_str(&table).unwrap();
    assert_eq!(old.primary_temp_source, Some(0));
    assert_eq!(old.fan_hysteresis_percent, Some(5));
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    std::fs::write(&r.cfg, text.replace(&lines, &table)).unwrap();
    let (code, _, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r.mock.environment(), before);
}

#[test]
fn an_old_value_the_config_rejects_is_printed_as_a_comment() {
    let r = rig("fan_external_timeout_s = 60\nfan_hysteresis_percent = 6");
    let (code, out, _) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0);
    assert!(out.contains("\n# fan_external_timeout_s = 0 "), "{out}");
    assert!(out.contains("\nfan_hysteresis_percent = 5\n"), "{out}");
}

/// `fan apply` refuses with exactly these reasons and sends nothing; `fan diff`
/// gives them as warnings.
fn refuses(r: &Rig, says: &[&str]) {
    let before = r.mock.environment();
    let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 3, "{says:?}: {out}{err}");
    assert_eq!(posts(r).len(), 0, "{says:?}");
    assert_eq!(r.mock.environment(), before);
    assert_eq!(err.lines().count(), says.len(), "{says:?}: {err}");
    for s in says {
        assert!(err.contains(s), "{s}: {err}");
    }
    // The same without --yes: refused before any question.
    let (code, _, unasked) = r.run(&["fan", "apply"]);
    assert_eq!((code, unasked), (3, err));
    assert_eq!(posts(r).len(), 0, "{says:?}");
    let (code, _, warned) = r.run(&["fan", "diff"]);
    assert_eq!(code, 5, "{warned}");
    assert_eq!(posts(r).len(), 0);
}

/// Declares one harmless change, so the refusal comes from the board alone.
fn refuses_board(key: &str, value: Option<Value>, says: &[&str]) {
    let r = rig("fan_update_interval_ms = 2000");
    r.mock.set_env(key, value);
    refuses(&r, says);
    let warned = r.run(&["fan", "diff"]).2;
    assert_eq!(warned.lines().count(), says.len(), "{warned}");
    assert!(warned.contains("would refuse"), "{warned}");
}

#[test]
fn refuses_a_board_curve_that_starts_at_zero() {
    refuses_board(
        "fan_curve",
        Some(curve(0)),
        &[
            "starts at 0%, which stops the fans",
            "below fan_cal_min_spin_percent 15",
            "not above fan_hysteresis_percent 5",
        ],
    );
    let mut falls = curve(30);
    falls[2]["fan_percent"] = json!(0);
    refuses_board(
        "fan_curve",
        Some(falls),
        &["stops the fans", "min_spin", "hysteresis"],
    );
    refuses_board("fan_curve", Some(json!([])), &["not five points"]);
}

#[test]
fn refuses_a_curve_below_the_boards_limits() {
    for (key, value, says) in [
        (
            "fan_min_drive_percent",
            31,
            "below fan_min_drive_percent 31",
        ),
        (
            "fan_cal_min_spin_percent",
            31,
            "below fan_cal_min_spin_percent 31",
        ),
        (
            "fan_hysteresis_percent",
            30,
            "not above fan_hysteresis_percent 30",
        ),
    ] {
        // The board's curve, and a declared one, both start at 30%.
        refuses_board(key, Some(json!(value)), &[says]);
        let r = rig(CURVE);
        r.mock.set_env(key, Some(json!(value)));
        refuses(&r, &[says]);
    }
    refuses(
        &rig("fan_hysteresis_percent = 30"),
        &["not above fan_hysteresis_percent 30"],
    );
    for (key, value) in [
        ("fan_min_drive_percent", 30),
        ("fan_cal_min_spin_percent", 30),
        ("fan_hysteresis_percent", 29),
    ] {
        let r = rig("fan_update_interval_ms = 2000");
        r.mock.set_env(key, Some(json!(value)));
        assert_eq!(r.run(&["fan", "apply", "--yes"]).0, 0, "{key}");
    }
}

#[test]
fn refuses_without_a_stored_calibration() {
    let key = "fan_cal_min_spin_percent";
    refuses_board(key, Some(json!(0)), &["min_spin_percent is 0: no stored"]);
    // Over 100 is also above the curve's start.
    refuses_board(
        key,
        Some(json!(101)),
        &["min_spin_percent is 101: no stored", "below fan_cal"],
    );
    refuses_board(key, None, &["fan_cal_min_spin_percent is missing"]);
}

#[test]
fn refuses_while_a_calibration_may_run() {
    for state in ["pending", "running", "?"] {
        let r = rig(CURVE);
        r.mock.set_calibration(state);
        refuses(&r, &["calibration state is"]);
    }
    for state in ["done", "aborted", "error"] {
        let r = rig(CURVE);
        r.mock.set_calibration(state);
        assert_eq!(r.run(&["fan", "apply", "--yes"]).0, 0, "{state}");
    }
}

#[test]
fn refuses_under_external_control() {
    let key = "use_external_fan_control";
    refuses_board(key, Some(json!(true)), &["use_external_fan_control is on"]);
    refuses_board(key, None, &["use_external_fan_control is missing"]);
}

#[test]
fn refuses_a_probe_without_a_reading() {
    refuses(&rig("primary_temp_source = 1"), &["the header probe"]);
    let r = rig(CURVE);
    r.mock.set_header_temp(Some(30.0));
    r.mock.set_onboard_valid(false);
    refuses(&r, &["the onboard probe"]);
    refuses_board(
        "primary_temp_source",
        Some(json!(2)),
        &["primary_temp_source is 2"],
    );
}

#[test]
fn refuses_all_when_the_firmware_lacks_a_declared_key() {
    let lines = format!("{CURVE}\nfan_external_timeout_s = 60");
    let r = old_firmware(&lines);
    let says = "fan_external_timeout_s: not supported by this firmware";
    refuses(&r, &[says]);
    let (code, out, _) = r.run(&["fan", "diff"]);
    assert_eq!(code, 5);
    assert!(out.contains(says), "{out}");

    let r = rig(&lines);
    assert_eq!(r.run(&["fan", "apply", "--yes"]).0, 0);
    assert_eq!(r.mock.environment()["fan_external_timeout_s"], json!(60));
}

#[test]
fn refuses_v1_0_0_rc() {
    let opts = Options {
        v1_0_0_rc: true,
        ..Options::default()
    };
    let r = Rig::with("a", "tok-a", opts, "");
    r.declare(CURVE);
    refuses(
        &r,
        &[
            "no fan calibration",
            "fan_cal_min_spin_percent is missing",
            "fan_min_drive_percent is missing",
        ],
    );
}

#[test]
fn a_failed_read_stops_before_the_write() {
    let fails: [fn(&Rig); 5] = [
        |r| r.mock.set_fan_fail(true),
        |r| r.mock.set_temp_fail(true),
        |r| r.mock.set_calibration_fail(true),
        |r| r.mock.set_settings_fail(true),
        |r| r.mock.set_drop(true),
    ];
    for (i, fail) in fails.iter().enumerate() {
        let r = rig(CURVE);
        fail(&r);
        let (code, _, err) = r.run(&["fan", "apply", "--yes"]);
        assert_eq!(code, 1, "{i}: {err}");
        assert_eq!(posts(&r).len(), 0, "{i}");
        // diff has no use for /api/fan.
        assert_eq!(r.run(&["fan", "diff"]).0, if i == 0 { 5 } else { 1 }, "{i}");
    }
}

#[test]
fn another_writers_change_survives() {
    let r = rig(CURVE);
    r.mock.change_before_post(map(json!({
        "fan_update_interval_ms": 3000, "field_from_newer_firmware": 7
    })));
    let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0, "{err}");
    let env = r.mock.environment();
    assert_eq!(env["fan_update_interval_ms"], json!(3000));
    assert_eq!(env["field_from_newer_firmware"], json!(7));
    assert!(
        out.contains("fan_update_interval_ms: 5000 -> 3000"),
        "{out}"
    );
    assert!(
        out.contains("field_from_newer_firmware: absent -> 7"),
        "{out}"
    );
}

#[test]
fn board_text_cannot_steer_the_terminal() {
    let evil = "x\u{1b}[2J\u{9b}31m\u{7f}\ntank a: FORGED";
    let r = rig(CURVE);
    r.mock.set_calibration(evil);
    r.mock.set_env("fan_pwm_base_hz", Some(json!(evil)));
    let mut said = vec![r.run(&["fan", "diff"])];
    r.mock.set_calibration("idle");
    r.mock.set_temp_source(evil);
    r.mock.set_power_state(evil);
    said.push(r.run(&["temp"]));
    said.push(r.run(&["status"]));
    r.mock
        .change_before_post(map(json!({evil: evil, "long": "y".repeat(100_000)})));
    said.push(r.run(&["fan", "apply", "--yes"]));
    for (i, (_, out, err)) in said.iter().enumerate() {
        let all = format!("{out}{err}");
        assert!(all.contains("FORGED"), "{i}: {all}");
        assert!(
            !all.chars().any(|c| c.is_control() && c != '\n'),
            "{i}: {all:?}"
        );
        assert!(
            all.lines().all(|l| !l.starts_with("tank a: FORGED")),
            "{i}: {all}"
        );
        assert!(all.len() < 5000, "{i}: {}", all.len());
    }
}

/// One POST, exit 1 and these words after `change`.
fn fails_after(change: impl Fn(&Rig), says: &str) {
    let r = rig(&format!("{CURVE}\nfan_update_interval_ms = 2000"));
    change(&r);
    let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 1, "{says}: {out}{err}");
    assert!(err.contains(says), "{says}: {err}");
    assert!(!out.contains("applied and read back"), "{out}");
    assert_eq!(posts(&r).len(), 1, "never retried");
}

#[test]
fn a_write_that_did_not_take_is_an_error() {
    // The firmware saves key by key, the curve last.
    fails_after(
        |r| r.mock.set_save_fail(Some("fan_curve")),
        "not applied: fan_curve",
    );
    fails_after(
        |r| {
            r.mock.change_after_post(AfterPost {
                environment: map(json!({"fan_update_interval_ms": 5000})),
                ..AfterPost::default()
            });
        },
        "not applied: fan_update_interval_ms: 5000 -> 2000",
    );
    fails_after(
        |r| {
            r.mock.change_after_post(AfterPost {
                fail_settings: true,
                ..AfterPost::default()
            });
        },
        "sent but not confirmed",
    );
}

#[test]
fn a_calibration_lost_or_started_by_the_write_is_an_error() {
    for (key, value, says) in [
        ("fan_cal_min_spin_percent", json!(0), "at any moment"),
        ("use_external_fan_control", json!(true), "is on"),
        ("fan_min_drive_percent", json!(60), "below fan_min_drive"),
    ] {
        fails_after(
            |r| {
                r.mock.change_after_post(AfterPost {
                    environment: map(json!({key: value})),
                    ..AfterPost::default()
                });
            },
            says,
        );
    }
    fails_after(
        |r| {
            r.mock.change_after_post(AfterPost {
                calibration: Some("running".into()),
                ..AfterPost::default()
            });
        },
        "calibration state is \"running\"",
    );
}

#[test]
fn a_lost_reply_is_settled_by_the_read_back() {
    let r = rig(CURVE);
    r.mock.set_lose_settings_reply(true);
    let (code, out, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("reading the settings back"), "{err}");
    assert!(out.contains("applied and read back"), "{out}");
    assert_eq!(posts(&r).len(), 1, "never retried");
    fails_after(
        |r| {
            r.mock.set_lose_settings_reply(true);
            r.mock.set_save_fail(Some("fan_update_interval_ms"));
        },
        "not applied: fan_update_interval_ms",
    );
}

#[test]
fn a_matching_board_is_fine_under_external_control() {
    let r = rig("fan_hysteresis_percent = 5");
    r.mock.set_external(true);
    let (code, out, _) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 0);
    assert!(out.contains("nothing sent"), "{out}");
    let (code, _, err) = r.run(&["fan", "diff"]);
    assert_eq!(code, 0);
    assert!(err.contains("would refuse"), "{err}");
    assert_eq!(posts(&r).len(), 0);
}

#[test]
fn nothing_declared_shows_the_board_and_writes_nothing() {
    let empty = Rig::new("a", "tok-a");
    empty.declare("");
    for r in [Rig::new("a", "tok-a"), empty] {
        r.mock.set_env("fan_external_timeout_s", Some(json!(60)));
        let (code, out, err) = r.run(&["fan", "diff"]);
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        assert!(out.contains("nothing declared"), "{out}");
        assert!(out.contains("fan_min_drive_percent"), "{out}");
        let (code, out, _) = r.run(&["fan", "apply", "--yes"]);
        assert_eq!(code, 0);
        assert!(out.contains("nothing declared"), "{out}");
        assert!(r.mock.writes().is_empty(), "{:?}", r.mock.writes());
    }
}

#[test]
fn the_board_table_of_an_empty_config_can_be_declared() {
    let r = Rig::new("a", "tok-a");
    r.mock.set_env("fan_external_timeout_s", Some(json!(60)));
    let out = r.run(&["fan", "diff"]).1;
    let lines: Vec<_> = out.lines().filter(|l| l.contains(" = ")).collect();
    assert_eq!(lines.len(), 5, "{out}");
    r.declare(&lines.join("\n"));
    let (code, out, _) = r.run(&["fan", "diff"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("the board matches"), "{out}");
}

#[test]
fn an_absent_key_is_not_compared() {
    let r = rig("fan_hysteresis_percent = 5");
    r.mock.set_env("fan_update_interval_ms", Some(json!(1234)));
    let (code, out, _) = r.run(&["fan", "diff"]);
    assert_eq!(code, 0);
    assert!(!out.contains("1234"), "{out}");
    assert!(out.contains("fan_pwm_base_hz 26000"), "{out}");
}

#[test]
fn a_bad_table_is_a_config_error_and_usage_stays_2() {
    let r = rig("fan_hysteresis_percent = 51");
    let (code, _, err) = r.run(&["fan", "apply", "--yes"]);
    assert_eq!(code, 1);
    assert!(err.contains("tank.environment: fan_hysteresis"), "{err}");
    let r = rig("fan_min_drive_percent = 20");
    let (code, _, err) = r.run(&["check-config"]);
    assert_eq!(code, 1);
    assert!(err.contains("fan_min_drive_percent"), "{err}");
    assert!(r.mock.log().is_empty());
    assert_eq!(r.run(&["fan", "apply", "--yes", "--force"]).0, 2);
}

/// The operator at the terminal: `then` happens while the question is open,
/// before `types` arrives.
struct Operator<'a> {
    asked: bool,
    then: &'a dyn Fn(),
    types: Cursor<&'a [u8]>,
}

impl Read for Operator<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !std::mem::replace(&mut self.asked, true) {
            (self.then)();
        }
        self.types.read(buf)
    }
}

/// `fan apply` on a terminal: the result, and whether it asked.
fn answer(r: &Rig, then: &dyn Fn(), types: &[u8]) -> (Result<u8, String>, bool) {
    let cfg = Config::load(&r.cfg).unwrap();
    let c = Client::new(&cfg.tank.url, &r.token, &cfg.tls).unwrap();
    let mut operator = BufReader::new(Operator {
        asked: false,
        then,
        types: Cursor::new(types),
    });
    let consent = Consent::Ask(&mut operator);
    let code = fan_apply("a", &c, &cfg.tank.environment, consent);
    (code, operator.get_ref().asked)
}

#[test]
fn only_a_typed_yes_writes() {
    for no in ["", "\n", "y\n", "no\n", "YES\n", "yes please\n", "\nyes\n"] {
        let r = rig(CURVE);
        assert_eq!(answer(&r, &|| {}, no.as_bytes()), (Ok(3), true), "{no:?}");
        assert_eq!(posts(&r).len(), 0, "{no:?}");
    }
    let r = rig(CURVE);
    assert_eq!(answer(&r, &|| {}, b"\xff\n"), (Ok(3), true));
    assert_eq!(posts(&r).len(), 0);
    assert_eq!(answer(&r, &|| {}, b"yes\n"), (Ok(0), true));
    assert_eq!(posts(&r).len(), 1);
}

#[test]
fn a_matching_or_refused_board_is_not_asked_about() {
    let r = rig("fan_hysteresis_percent = 5");
    assert_eq!(answer(&r, &|| {}, b"yes\n"), (Ok(0), false));
    assert_eq!(posts(&r).len(), 0);
    let (code, out, err) = r.run(&["fan", "apply"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");

    let r = rig(CURVE);
    r.mock.set_external(true);
    assert_eq!(answer(&r, &|| {}, b"yes\n"), (Ok(3), false));
    assert_eq!(posts(&r).len(), 0);
}

#[test]
fn without_a_terminal_it_does_not_wait_and_wants_yes() {
    let r = rig(CURVE);
    // The write end stays open and holds a yes: neither read nor waited for.
    let (stdin, mut keep) = std::io::pipe().unwrap();
    std::io::Write::write_all(&mut keep, b"yes\n").unwrap();
    let o = r
        .command(&["fan", "apply"])
        .stdin(Stdio::from(stdin))
        .output()
        .unwrap();
    let err = String::from_utf8(o.stderr).unwrap();
    assert_eq!(o.status.code(), Some(3), "{err}");
    assert!(err.contains("use --yes"), "{err}");
    assert_eq!(posts(&r).len(), 0);
    drop(keep);
    assert_eq!(r.run(&["fan", "apply", "--yes"]).0, 0);
    assert_eq!(posts(&r).len(), 1);
}

#[test]
fn it_says_what_the_fan_will_do() {
    let clear = "within about a second and with no ramp. Keep clear of the fans.";
    for (temp, says) in [
        (45.0, "speed up from 40% to about 75%"),
        (35.7, "speed up from 40% to about 42%"),
        (35.3, "stay about the same, 40% now and about 41% after"),
        (35.0, "stay about the same, 40% now and about 40% after"),
        (34.0, "stay about the same, 40% now and about 39% after"),
        (33.0, "slow down from 40% to about 38%"),
    ] {
        let r = rig(CURVE);
        r.mock.set_board_temp(temp);
        let (code, out, _) = r.run(&["fan", "apply"]);
        assert_eq!(code, 3);
        assert!(out.contains(says), "{says}: {out}");
        assert_eq!(out.contains(clear), says.starts_with("speed"), "{out}");
        assert_eq!(posts(&r).len(), 0);
    }
}

#[test]
fn a_board_that_changes_while_the_question_is_open_is_not_written() {
    type Change = fn(&Rig);
    let changes: [(&str, Change); 6] = [
        ("calibration", |r| r.mock.set_calibration("running")),
        ("external control", |r| r.mock.set_external(true)),
        ("expected speed", |r| r.mock.set_board_temp(45.0)),
        ("old value", |r| {
            r.mock.set_env("fan_update_interval_ms", Some(json!(3000)));
        }),
        ("declared but matching", |r| {
            r.mock.set_env("fan_hysteresis_percent", Some(json!(6)));
        }),
        ("now as declared", |r| {
            let want = Config::load(&r.cfg).unwrap().tank.environment;
            r.mock.set_environment(want.over(&r.mock.environment()));
        }),
    ];
    for (what, change) in changes {
        let r = rig(&format!(
            "{CURVE}\nfan_update_interval_ms = 2000\nfan_hysteresis_percent = 5"
        ));
        assert_eq!(
            answer(&r, &|| change(&r), b"yes\n"),
            (Ok(3), true),
            "{what}"
        );
        assert_eq!(posts(&r).len(), 0, "{what}");
    }
    let r = rig(CURVE);
    let (code, asked) = answer(&r, &|| r.mock.set_settings_fail(true), b"yes\n");
    assert!(code.is_err() && asked);
    assert_eq!(posts(&r).len(), 0);
}
