//! The metrics text is pinned to a golden file.

use tankard::client::{DeviceInfo, Status};
use tankard::metrics::{FanShadow, Snapshot, render};
use tankard::smart::Reading;

#[test]
fn metrics_match_golden() {
    let status: Status = serde_json::from_str(
        r#"{"uptime": 90000, "temperature": {"valid": true, "active_source": "onboard"},
            "fan": {"valid": true, "rpm": 1200, "speed_percent": 40, "fault": false},
            "power": {"state": "on"}, "beacon": false}"#,
    )
    .unwrap();
    let info = DeviceInfo {
        serial: "S1".into(),
        version: "1.0.0 (abc1234)".into(),
        firmware_version: "1.0.0".into(),
        board_revision: "1".into(),
    };
    let drives = [
        ("ata-D1".to_owned(), Reading::Celsius(34.0)),
        ("ata-D2".to_owned(), Reading::Standby),
        ("ata-D3".to_owned(), Reading::Unknown),
    ];
    let fan = FanShadow {
        inputs: vec![("ata-D1".into(), 34.0), ("ata-D2".into(), 30.0)],
        target_percent: 42,
        mode: "drive",
    };
    let got = render(
        "shelf-a",
        1_700_000_000,
        &Snapshot {
            status: Some(&status),
            tach_valid: Some(true),
            firmware: Some(&info),
            drives: &drives,
            fan: &fan,
            reboots_seen: 1,
            driving: Some(true),
            held_without_timeout: Some(false),
        },
    );
    let path = format!("{}/tests/golden/metrics.prom", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("TANKARD_BLESS").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    assert_eq!(got, std::fs::read_to_string(&path).unwrap());
}
