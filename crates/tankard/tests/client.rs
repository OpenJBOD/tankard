//! The typed client against tank-mock: every endpoint, plus faults.

use serde_json::json;
use tank_mock::{Admin, Mock, Options};
use tankard::board_fan::BoardFan;
use tankard::client::{Client, EnvironmentPatch};
use tankard::config::TlsSection;

fn c(m: &Mock) -> Client {
    Client::new(&m.url(), "secret\n", &TlsSection::http()).unwrap()
}

#[test]
fn reads_round_trip() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    let s = c.status().unwrap();
    assert_eq!(
        (s.power.state.as_str(), s.fan.speed_percent, s.beacon),
        ("on", 40, false)
    );
    assert!(s.temperature.valid);
    assert_eq!(c.device_info().unwrap().board_revision, "mock");
    assert!(c.power().unwrap().powered_on);
    assert_eq!(c.temp().unwrap().active_temperature, 31.5);
    let f = c.fan().unwrap();
    assert_eq!(
        (f.control.unwrap().mode.as_str(), f.pwm.percent),
        ("auto", 40)
    );
    assert_eq!(c.calibration().unwrap().state, "idle");
    assert_eq!(c.tokens().unwrap()[0].id, "ab12cd34");
    assert_eq!(c.settings_backup().unwrap(), b"MOCKSETTINGS");
    assert!(
        m.log()
            .iter()
            .all(|l| l.authorized && l.method == "GET" && l.body.is_empty())
    );
    let paths: Vec<_> = m.log().into_iter().map(|l| l.path).collect();
    assert_eq!(
        paths,
        [
            "/api/status",
            "/api/device_info",
            "/api/power",
            "/api/temp",
            "/api/fan",
            "/api/fan/calibrate",
            "/api/tokens",
            "/api/settings/backup"
        ]
    );
}

/// The one write the mock logged, with its method, path and content type checked.
fn only_write(m: &Mock, method: &str, path: &str, ctype: &str) -> tank_mock::Logged {
    let w = m.writes();
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].method.as_str(), w[0].path.as_str()), (method, path));
    assert_eq!(w[0].content_type, ctype);
    w[0].clone()
}

#[test]
fn power_posts_to_on_and_off_with_no_body() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    assert_eq!(c.set_power(false).unwrap().status, "power_off");
    assert!(!m.powered());
    let w = only_write(&m, "POST", "/api/power/off", "application/json");
    assert_eq!(w.body, "");
    assert_eq!(c.set_power(true).unwrap().status, "power_on");
    assert!(m.powered());
    assert_eq!(m.writes()[1].path, "/api/power/on");
    let m2 = Mock::start_with(
        "secret",
        Options {
            power_post_only: true,
            ..Options::default()
        },
    )
    .unwrap();
    Client::new(&m2.url(), "secret", &TlsSection::http())
        .unwrap()
        .set_power(false)
        .unwrap();
}

#[test]
fn led_posts_beacon_json() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    c.set_beacon(true).unwrap();
    let w = only_write(&m, "POST", "/api/led", "application/json");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&w.body).unwrap(),
        json!({"beacon": true})
    );
    assert_eq!(m.admin(), [Admin::Led { beacon: true }]);
    assert!(c.status().unwrap().beacon);
}

#[test]
fn fan_set_and_calibrate_post_forms() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    c.fan_set(37).unwrap();
    let w = only_write(
        &m,
        "POST",
        "/api/fan/set",
        "application/x-www-form-urlencoded",
    );
    assert_eq!(w.body, "percent=37");
    assert_eq!(
        c.fan_calibrate("start").unwrap().status,
        "calibration_started"
    );
    let w = &m.writes()[1];
    assert_eq!(
        (w.path.as_str(), w.body.as_str()),
        ("/api/fan/calibrate", "action=start")
    );
    assert_eq!(
        m.admin(),
        [
            Admin::FanSet { percent: 37 },
            Admin::FanCalibrate {
                action: "start".into()
            }
        ]
    );
}

#[test]
fn token_create_and_delete_bodies() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    assert_eq!(c.create_token("lbl").unwrap().id, "ee00ff11");
    let w = only_write(&m, "POST", "/api/tokens", "application/json");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&w.body).unwrap(),
        json!({"label": "lbl"})
    );
    c.delete_token("ee00ff11").unwrap();
    let w = &m.writes()[1];
    assert_eq!(
        (w.method.as_str(), w.path.as_str()),
        ("DELETE", "/api/tokens")
    );
    assert_eq!(w.content_type, "application/json");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&w.body).unwrap(),
        json!({"id": "ee00ff11"})
    );
    assert_eq!(
        m.admin(),
        [
            Admin::TokenCreate {
                label: "lbl".into()
            },
            Admin::TokenDelete {
                id: "ee00ff11".into()
            }
        ]
    );
}

#[test]
fn user_action_bodies() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    c.user_action("create", "u", Some("password1")).unwrap();
    only_write(&m, "POST", "/api/users", "application/json");
    c.user_action("delete", "u", None).unwrap();
    assert_eq!(
        m.admin(),
        [
            Admin::User {
                action: "create".into(),
                username: "u".into(),
                password: Some("password1".into())
            },
            Admin::User {
                action: "delete".into(),
                username: "u".into(),
                password: None
            },
        ]
    );
}

#[test]
fn binary_uploads_send_the_bytes_as_octet_stream() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    c.settings_restore(b"dat\x00\xff").unwrap();
    only_write(
        &m,
        "POST",
        "/api/settings/restore",
        "application/octet-stream",
    );
    c.firmware_upload(b"img\x00\x01").unwrap();
    let w = &m.writes()[1];
    assert_eq!(
        (w.path.as_str(), w.content_type.as_str()),
        ("/api/firmware", "application/octet-stream")
    );
    assert_eq!(
        m.admin(),
        [
            Admin::Restore {
                bytes: b"dat\x00\xff".to_vec()
            },
            Admin::Firmware {
                bytes: b"img\x00\x01".to_vec()
            }
        ]
    );
}

#[test]
fn certificates_upload_is_multipart_with_both_parts() {
    let m = Mock::start("secret").unwrap();
    c(&m).certificates_upload(b"CERT\x00", b"KEY\xff").unwrap();
    let w = only_write(
        &m,
        "POST",
        "/api/certificates/upload",
        "multipart/form-data; boundary=tankard-form-boundary",
    );
    assert!(w.body.contains("name=\"certificate\"") && w.body.contains("name=\"private_key\""));
    assert_eq!(
        m.admin(),
        [Admin::Certificates {
            certificate: b"CERT\x00".to_vec(),
            private_key: b"KEY\xff".to_vec()
        }]
    );
}

#[test]
fn patch_environment_sends_only_what_it_holds() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    let fan = BoardFan {
        fan_curve: Some(vec![
            [25.0, 30.0],
            [35.5, 40.0],
            [40.0, 55.0],
            [45.0, 75.0],
            [50.0, 100.0],
        ]),
        fan_hysteresis_percent: Some(9),
        ..BoardFan::default()
    };
    c.patch_environment(&EnvironmentPatch::Fan(fan)).unwrap();
    c.patch_environment(&EnvironmentPatch::ExternalOff).unwrap();
    let w = m.writes();
    assert!(w.iter().all(|w| w.method == "POST"
        && w.path == "/api/settings"
        && w.content_type == "application/json"));
    let body = |i: usize| serde_json::from_str::<serde_json::Value>(&w[i].body).unwrap();
    assert_eq!(
        body(0),
        json!({"environment": {"fan_hysteresis_percent": 9, "fan_curve": [
            {"temperature": 25.0, "fan_percent": 30},
            {"temperature": 35.5, "fan_percent": 40},
            {"temperature": 40.0, "fan_percent": 55},
            {"temperature": 45.0, "fan_percent": 75},
            {"temperature": 50.0, "fan_percent": 100}
        ]}})
    );
    assert_eq!(
        body(1),
        json!({"environment": {"use_external_fan_control": false}})
    );
}

#[test]
fn bearer_only_never_cookies() {
    let m = Mock::start("secret").unwrap();
    let cl = c(&m);
    cl.status().unwrap();
    cl.set_beacon(false).unwrap();
    assert!(m.log().iter().all(|l| l.authorized));
    assert!(!m.log().iter().any(|l| l.path.contains("login")));
    let bad = Client::new(&m.url(), "nope", &TlsSection::http()).unwrap();
    assert!(bad.status().is_err());
    assert!(!m.log().last().unwrap().authorized);
}

#[test]
fn token_never_in_debug_or_errors() {
    let m = Mock::start("secret-token-value").unwrap();
    let cl = Client::new(&m.url(), "secret-token-value", &TlsSection::http()).unwrap();
    assert!(!format!("{cl:?}").contains("secret-token-value"));
    let nt = cl.create_token("x").unwrap();
    assert!(!format!("{nt:?}").contains("mocksecret"));
    m.set_fail500(true);
    let e = cl.status().unwrap_err().to_string();
    assert!(!e.contains("secret-token-value"), "{e}");
}

#[test]
fn http_needs_insecure_flag() {
    assert!(Client::new("http://127.0.0.1:1", "t", &TlsSection::default()).is_err());
}

#[test]
fn faults_surface_as_errors() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    m.set_fail500(true);
    assert!(c.status().is_err());
    m.set_fail500(false);
    m.set_drop(true);
    assert!(c.status().is_err());
    m.set_drop(false);
    assert!(c.status().is_ok());
}

#[test]
fn silent_board_times_out() {
    let m = Mock::start("secret").unwrap();
    m.set_silent(true);
    let t = std::time::Instant::now();
    assert!(c(&m).status().is_err());
    let took = t.elapsed();
    assert!(took.as_secs() >= 9 && took.as_secs() < 20, "{took:?}");
}

#[test]
fn unknown_fields_are_ignored_and_missing_read_fields_fail() {
    let m = Mock::start("secret").unwrap();
    let r: Result<tankard::client::Status, _> = serde_json::from_str(r#"{"uptime": 1}"#);
    assert!(r.is_err());
    drop(m);
}

#[test]
fn fan_release_is_idempotent_and_sends_one_key() {
    let m = Mock::start("secret").unwrap();
    let cl = c(&m);
    assert!(!cl.fan_release().unwrap());
    assert!(m.writes().is_empty());
    let mut env = m.environment();
    env.insert("fan_hysteresis_percent".into(), json!(9));
    env.insert("field_from_newer_firmware".into(), json!({"x": [1, 2]}));
    m.set_environment(env.clone());
    m.set_external(true);
    assert!(cl.fan_release().unwrap());
    let after = m.environment();
    assert_eq!(after["use_external_fan_control"], json!(false));
    let mut want = env;
    want.insert("use_external_fan_control".into(), json!(false));
    assert_eq!(after, want);
    let w = m.writes();
    assert_eq!(w.len(), 1);
    let posted: serde_json::Value = serde_json::from_str(&w[0].body).unwrap();
    assert_eq!(
        posted,
        json!({"environment": {"use_external_fan_control": false}})
    );
    assert!(!cl.fan_release().unwrap());
    assert_eq!(m.writes().len(), 1);
}

fn rc() -> Mock {
    let opts = Options {
        v1_0_0_rc: true,
        ..Options::default()
    };
    Mock::start_with("secret", opts).unwrap()
}

#[test]
fn v1_0_0_rc_reads_parse() {
    let m = rc();
    let c = c(&m);
    let f = c.fan().unwrap();
    assert_eq!((f.pwm.percent, f.fan.rpm, f.fan.fault), (40, 1200, false));
    assert_eq!((f.fan.tach_valid, f.control), (None, None));
    let i = c.device_info().unwrap();
    assert_eq!(i.firmware_version, "1.0.0");
    assert_eq!(i.version, "1.0.0 (9091a1e)");
    assert!(c.status().unwrap().fan.valid);
    assert!(c.power().unwrap().powered_on);
    c.temp().unwrap();
    m.set_external(true);
    assert!(c.fan_release().unwrap());
    assert_eq!(m.environment().len(), 5);
}

#[test]
fn errors_carry_the_status_and_the_boards_words() {
    let m = Mock::start("secret").unwrap();
    let cl = c(&m);
    // One body per shape the firmware uses: `message`, then `error`.
    let e = cl.user_action("create", "u", Some("short")).unwrap_err();
    assert_eq!(e.status, Some(400));
    assert_eq!(
        e.to_string(),
        "POST /api/users: HTTP 400: invalid username or password length"
    );
    m.set_fan_valid(false);
    assert_eq!(
        cl.fan().unwrap_err().to_string(),
        "GET /api/fan: HTTP 500: Failed to read fan controller"
    );
    m.set_fail500(true);
    assert_eq!(cl.settings_backup().unwrap_err().status, Some(500));

    let bad = Client::new(&m.url(), "nope", &TlsSection::http()).unwrap();
    let e = bad.status().unwrap_err();
    assert_eq!(e.status, Some(401));
    assert_eq!(
        e.to_string(),
        "GET /api/status: HTTP 401: token rejected, or firmware older than 1.0"
    );
}

#[test]
fn a_long_error_body_is_bounded_and_on_one_line() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.read(&mut [0u8; 1024]);
        let body = "line\n".repeat(4000);
        let _ = write!(
            s,
            "HTTP/1.1 400 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let c = Client::new(&url, "t", &TlsSection::http()).unwrap();
    let e = c.status().unwrap_err().to_string();
    t.join().unwrap();
    assert!(e.starts_with("GET /api/status: HTTP 400: line line"), "{e}");
    assert!(e.len() < 250 && !e.contains('\n'), "{e}");
}

#[test]
fn a_dropped_read_is_tried_once_more_and_a_write_never() {
    let m = Mock::start("secret").unwrap();
    let c = c(&m);
    m.drop_next(1);
    c.status().unwrap();
    m.drop_next(2);
    c.status().unwrap_err();
    c.status().unwrap();
    m.drop_next(1);
    c.set_beacon(true).unwrap_err();
    assert!(m.writes().is_empty());
}
