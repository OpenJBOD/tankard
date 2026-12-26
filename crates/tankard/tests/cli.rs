//! The real binary against tank-mock: one-shots, the power guard, fan release.
#![cfg(unix)]

mod common;
use common::Rig;
use serde_json::json;
use tank_mock::Options;

#[test]
fn one_shots() {
    let r = Rig::new("a", "tok-a");
    let (c, out, _) = r.run(&["status"]);
    assert_eq!(c, 0);
    assert!(out.contains("tank a: power on fan 40%"), "{out}");
    assert!(r.run(&["temp"]).1.contains("31.5 C"));
    assert!(r.run(&["fan"]).1.contains("mode auto"));
    assert!(r.run(&["power"]).1.contains("power on"));
    assert_eq!(r.run(&["led", "on"]).0, 0);
    assert!(r.run(&["led"]).1.contains("beacon on"));
    assert!(r.run(&["check-config"]).1.contains("config ok"));
    let d = r.run(&["check-config", "--dropin"]).1;
    assert_eq!(
        d,
        format!(
            "[Service]\nIPAddressAllow=127.0.0.1\nReadWritePaths={}\n",
            r.prom.display()
        )
    );
    assert!(r.mock.log().iter().all(|l| l.authorized));
}

#[test]
fn tank_flag_resolves_the_instance_name() {
    let run = |name: &str| {
        let home = std::env::temp_dir();
        let o = std::process::Command::new(common::BIN)
            .args(["--tank", name, "status"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .output()
            .unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, err) = run("Bad Name");
    assert_eq!(code, Some(1));
    assert!(err.contains("must match [a-z0-9]"), "{err}");
    let (code, err) = run("good-name");
    assert_eq!(code, Some(1));
    assert!(!err.contains("must match"), "{err}");
}

#[test]
fn pin_sha256_on_an_http_url_is_refused() {
    let r = Rig::new("a", "tok-a");
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    let pin = format!("[tls]\npin_sha256 = \"{}\"\n", "a".repeat(64));
    std::fs::write(&r.cfg, text.replace("[tls]\n", &pin)).unwrap();
    let (code, _, err) = r.run(&["check-config"]);
    assert_ne!(code, 0);
    assert!(err.contains("pin_sha256"), "{err}");
}

/// `check-config` output after replacing `from` with `to` in a config with one drive.
fn check_config(from: &str, to: &str) -> String {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-A", None);
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    assert!(text.contains(from), "{from}");
    std::fs::write(&r.cfg, text.replace(from, to)).unwrap();
    let (code, out, err) = r.run(&["check-config"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("config ok"), "{out}");
    err
}

#[test]
fn check_config_is_quiet_when_nothing_is_missing() {
    assert_eq!(check_config("[tank]", "[tank]"), "");
}

#[test]
fn check_config_warns_about_an_unset_guard() {
    let e = check_config("off_guard", "# off_guard");
    assert!(e.contains("power.off_guard is not set"), "{e}");
}

#[test]
fn check_config_warns_about_a_missing_guard() {
    let e = check_config("/bin/sh", "/nonexistent/guard");
    assert!(e.contains("power.off_guard /nonexistent/guard"), "{e}");
}

#[test]
fn check_config_warns_about_a_missing_smartctl() {
    let e = check_config("/smartctl\"", "/no-smartctl\"");
    assert!(e.contains("smart.smartctl "), "{e}");
}

#[test]
fn check_config_warns_about_a_missing_metrics_dir() {
    let e = check_config("/prom\"", "/no-prom\"");
    assert!(e.contains("metrics.dir "), "{e}");
}

#[test]
fn check_config_refuses_a_listener_beyond_loopback_without_the_opt_in() {
    let listen = "listen = \"0.0.0.0:10070\"";
    let r = Rig::new("a", "tok-a");
    r.set_metrics(&format!("{listen}\n"));
    let (code, _, err) = r.run(&["check-config"]);
    assert_eq!(code, 1);
    assert!(err.contains("metrics.listen_beyond_loopback"), "{err}");
    let e = check_config(
        "[metrics]",
        &format!("[metrics]\n{listen}\nlisten_beyond_loopback = true"),
    );
    assert!(e.contains("IPAddressAllow= line for each scraper"), "{e}");
}

#[test]
fn check_config_warns_about_an_unmatched_glob() {
    let e = check_config("/ata-*", "/nvme-*");
    assert!(
        e.contains("smart.devices ") && e.contains("matches no drive"),
        "{e}"
    );
}

#[test]
fn wait_rejects_the_removed_powered_flag() {
    let r = Rig::new("a", "tok-a");
    assert_eq!(r.run(&["wait", "--powered", "--timeout", "1"]).0, 2);
}

#[test]
fn power_on_and_guarded_off() {
    let r = Rig::new("a", "tok-a");
    assert_eq!(r.run(&["power", "off"]).0, 0);
    assert!(!r.mock.powered());
    assert!(
        r.mock
            .writes()
            .iter()
            .any(|w| w.method == "POST" && w.path == "/api/power/off")
    );
    assert_eq!(r.run(&["power", "on"]).0, 0);
    assert!(r.mock.powered());
}

fn refused(guard: &str) {
    let r = Rig::with("a", "tok-a", Options::default(), guard);
    let (code, _, err) = r.run(&["power", "off"]);
    assert_eq!(code, 3, "guard {guard:?}: {err}");
    assert!(
        r.mock.log().is_empty(),
        "board contacted despite refusal: {:?}",
        r.mock.log()
    );
    assert!(r.mock.powered());
}

#[test]
fn guard_exit_nonzero_refuses() {
    refused(r#"["/bin/sh", "-c", "exit 1"]"#);
}
#[test]
fn guard_signal_refuses() {
    refused(r#"["/bin/sh", "-c", "kill -9 $$"]"#);
}
#[test]
fn guard_timeout_refuses() {
    refused(r#"["/bin/sh", "-c", "sleep 30"]"#);
}
#[test]
fn guard_relative_path_refuses() {
    refused(r#"["true"]"#);
}
#[test]
fn guard_grandchild_does_not_hang() {
    let t = std::time::Instant::now();
    refused(r#"["/bin/sh", "-c", "sleep 600 & sleep 600"]"#);
    assert!(t.elapsed() < std::time::Duration::from_secs(8));
}
#[test]
fn guard_leftover_grandchild_exit_zero_is_bounded() {
    let r = Rig::with(
        "a",
        "tok-a",
        Options::default(),
        r#"["/bin/sh", "-c", "sleep 600 & exit 0"]"#,
    );
    let t = std::time::Instant::now();
    let (code, _, err) = r.run(&["power", "off"]);
    assert_eq!(code, 0, "{err}");
    assert!(t.elapsed() < std::time::Duration::from_secs(8));
}
#[test]
fn guard_spawn_failure_refuses() {
    refused(r#"["/nonexistent/guard"]"#);
}
#[test]
fn guard_missing_key_refuses() {
    refused("");
}
#[test]
fn guard_empty_argv_refuses() {
    refused("[]");
}

#[test]
fn fan_release_via_binary_keeps_other_fields() {
    let r = Rig::new("a", "tok-a");
    let mut env = r.mock.environment();
    env.insert("fan_hysteresis_percent".into(), json!(7));
    r.mock.set_environment(env.clone());
    r.mock.set_external(true);
    let (c, out, _) = r.run(&["fan", "release"]);
    assert_eq!((c, out.contains("released")), (0, true), "{out}");
    env.insert("use_external_fan_control".into(), json!(false));
    assert_eq!(r.mock.environment(), env);
    let (c, out, _) = r.run(&["fan", "release"]);
    assert_eq!((c, out.contains("already released")), (0, true));
    assert_eq!(r.mock.writes().len(), 1);
}

#[test]
fn wait_powered() {
    let r = Rig::new("a", "tok-a");
    assert_eq!(r.run(&["wait", "--timeout", "5"]).0, 0);
    r.mock.set_powered(false);
    let t = std::time::Instant::now();
    assert_eq!(r.run(&["wait", "--timeout", "1"]).0, 4);
    assert!(t.elapsed().as_secs() < 5);
}

#[test]
fn wait_retries_a_failed_power_read() {
    let r = Rig::new("a", "tok-a");
    r.mock.set_fail500(true);
    let mut child = r.command(&["wait", "--timeout", "20"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none());
    r.mock.set_fail500(false);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn wait_sees_power_arrive() {
    let r = Rig::new("a", "tok-a");
    r.mock.set_powered(false);
    let mut child = r.command(&["wait", "--timeout", "20"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    r.mock.set_powered(true);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn fan_and_status_on_v1_0_0_rc() {
    let opts = Options {
        v1_0_0_rc: true,
        ..Options::default()
    };
    let r = Rig::with("a", "tok-a", opts, "");
    let (code, out, err) = r.run(&["fan"]);
    assert_eq!(
        (code, out.as_str()),
        (0, "tank a: fan 40% 1200 rpm fault false\n"),
        "{err}"
    );
    assert!(r.run(&["status"]).1.contains("fan 40% 1200 rpm uptime"));
}

#[test]
fn an_unreadable_fan_is_not_zero_rpm() {
    let r = Rig::new("a", "tok-a");
    r.mock.set_fan_valid(false);
    let (code, out, _) = r.run(&["status"]);
    assert_eq!(code, 0);
    assert!(out.contains("fan unreadable uptime"), "{out}");
    let (code, _, err) = r.run(&["fan"]);
    assert_eq!(code, 1);
    assert!(err.contains("Failed to read fan controller"), "{err}");
}

#[test]
fn wait_stops_on_a_rejected_token() {
    let r = Rig::new("a", "tok-a");
    std::fs::write(r.cred.join("token"), "wrong\n").unwrap();
    let (code, _, err) = r.run(&["wait", "--timeout", "20"]);
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("token rejected, or firmware older than 1.0"),
        "{err}"
    );
    assert_eq!(r.mock.log().len(), 1, "no retry");
}
