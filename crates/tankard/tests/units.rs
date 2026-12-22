//! The shipped systemd units keep the properties the design depends on.

fn root() -> String {
    format!("{}/../..", env!("CARGO_MANIFEST_DIR"))
}

fn read(name: &str) -> String {
    std::fs::read_to_string(format!("{}/contrib/systemd/{name}", root())).unwrap()
}

#[test]
fn template_is_per_instance_and_hardened() {
    let u = read("tankard@.service");
    for want in [
        "Type=notify",
        "WatchdogSec=60",
        "Restart=on-failure",
        "ExecStart=/usr/bin/tankard --tank %i run",
        "LoadCredential=token:/etc/credstore/tankard-%i.token",
        "ConditionPathExists=/etc/tankard/%i.toml",
        "IPAddressDeny=any",
        "DynamicUser=yes",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "CapabilityBoundingSet=CAP_SYS_RAWIO",
        "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
        "PartOf=tankard.target",
        "WantedBy=tankard.target",
    ] {
        assert!(u.lines().any(|l| l == want), "missing {want}");
    }
    for forbidden in ["IPAddressAllow=", "ReadWritePaths="] {
        assert!(
            u.lines().all(|l| !l.starts_with(forbidden)),
            "{forbidden} belongs in the per-instance host drop-in"
        );
    }
    // Each of these sets or implies a device filter, and smartctl loses the drives.
    for closes_dev in ["ProtectClock=", "PrivateDevices=", "DevicePolicy="] {
        assert!(
            u.lines().all(|l| !l.starts_with(closes_dev)),
            "{closes_dev} hides the drives from smartctl"
        );
    }
    assert!(
        u.lines()
            .all(|l| l.starts_with('#') || !l.contains("fan release")),
        "v0.1 shadow unit must not write on stop"
    );

    for l in u.lines().filter(|l| l.contains("/etc/")) {
        assert!(
            l.starts_with('#') || l.contains("%i"),
            "not per instance: {l}"
        );
    }
}

#[test]
fn target_groups_instances() {
    let t = read("tankard.target");
    assert!(t.contains("[Install]") && t.contains("WantedBy=multi-user.target"));
}

#[test]
fn no_dist_dir_in_the_repo() {
    assert!(
        !std::path::Path::new(&root()).join("dist").exists(),
        "dist/ is the release lane output dir"
    );
}
