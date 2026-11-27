# Changelog

## Unreleased
- v0.1: typed client, CLI one-shots (`status`, `temp`, `fan`, `power`, `led`, `check-config`, `wait`), guarded `power off`, `fan release`, the daemon (board and smartctl polling, atomic textfile metrics, shadow fan loop, sd_notify), config validation, systemd template, and tank-mock.
- HTTPS with SPKI pinning: `tls.pin_sha256` (curl `--pinnedpubkey` form) is required for https urls; `tank-mock` can serve TLS.
- Metrics: `openjbod_fan_tach_valid` gauge from `/api/fan` `tach_valid` (absent when that read fails), so a fan-fault alert can ignore boards with no tach wired.
- Metrics: `openjbod_info{firmware_version}` gauge from `/api/device_info`, read once and again after a reboot (absent when the read fails).
- `wait` keeps retrying a failed power read until the deadline.
- `contrib/alerts.yml`: Prometheus rules for `tankard_up`, a stale textfile, fan fault and drive reads.
