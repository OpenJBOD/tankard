//! The shipped systemd units keep the properties the design depends on.

fn read(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../../dist/systemd/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn template_is_per_instance_and_hardened() {
    let u = read("tankard@.service");
    for want in [
        "Type=notify",
        "WatchdogSec=60",
        "ExecStart=/usr/bin/tankard --tank %i run",
        "ExecStopPost=/usr/bin/tankard --tank %i fan release",
        "LoadCredential=token:/etc/credstore/tankard-%i.token",
        "IPAddressDeny=any",
        "DynamicUser=yes",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "PartOf=tankard.target",
        "WantedBy=tankard.target",
    ] {
        assert!(u.lines().any(|l| l == want), "missing {want}");
    }
    assert!(
        u.lines().all(|l| !l.starts_with("IPAddressAllow=")),
        "allow belongs in the host drop-in"
    );
}

#[test]
fn target_groups_instances() {
    let t = read("tankard.target");
    assert!(t.contains("[Install]") && t.contains("WantedBy=multi-user.target"));
}
