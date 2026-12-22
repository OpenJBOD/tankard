# tankard: design

A host-side daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards running the Tank firmware. By default it runs in shadow mode: it reads the board and drives, exports metrics, and computes the fan target without writing it. `fan.mode = "drive"` writes it, on firmware that can time out a silent host. Power changes come from the CLI only, behind a guard. Apache-2.0, matching Tank; clean-room, with no code from GPL or AGPL fan tools.

## Architecture
- One Cargo workspace. `crates/tankard` is a lib plus bin (client, config, fan, smart, guard, metrics, serve, daemon, cli). `crates/tank-mock` is a stateful Tank model for tests (`publish = false`).
- One process per board, `tankard@<name>.service`. Everything per board hangs off `<name>`: `/etc/tankard/<name>.toml`, `LoadCredential=` of the token, its own metrics port or `tankard-<name>.prom`, and a host drop-in from `check-config --dropin`.
- The daemon polls the board every 10 s and starts a smartctl round every 60 s on its own thread, so a slow drive holds up neither the poll nor the systemd watchdog. Each poll computes the fan target and renders the metrics text once, for either or both outputs: `GET /metrics` on `metrics.listen`, and a textfile in `metrics.dir`, written atomically (temp file, then rename).
- The listener has its own thread and only ever reads the last rendered text, so a scrape contacts neither the board nor a drive, and a slow scraper holds up neither the poll nor the watchdog. It serves one connection at a time, each with 2 s in total and an 8 KiB request head. Until the first poll ends it answers 503.
- The daemon holds a `client::Reader`, which has no write methods. Drive mode adds a `client::FanWriter`, whose only method is `fan_set`, so any other write from the daemon fails to compile.
- The client is typed for the whole Tank API, bearer token only, never cookies. Types are lenient on unknown fields and strict on fields we read, except the fan fields that v1.0.0-rc does not send.

## Invariants
- Fail closed for data, fail hot for hardware. Any unknown drive temperature gives a 100% target.
- The daemon exits at startup if `metrics.dir` takes no file or `metrics.listen` cannot be bound, and reports ready only after both. A write or an accept that fails later is logged and the loop goes on; the `TankardStale` and `TankardScrapeFailed` alerts cover them.
- `power off` runs `power.off_guard` first. Only exit 0 within the timeout allows the off; a nonzero exit, signal, timeout, spawn failure, bad config or absent guard refuses with exit 3 and never contacts the board.
- The guard runs in its own process group with a bounded wait, and the group is killed with a POSIX `kill -s KILL -- -PID` after exit or timeout, so a leftover child cannot hang the call. A child stuck in the kernel is waited for 1 s after the kill, then left behind; smartctl runs the same way.
- The guard path must be absolute (no PATH lookup); the same holds for the smartctl path.
- The target is clamped to `[max(min_percent, board curve at the board temperature), 100]`, so it is never quieter than stock. An unknown board curve gives 100%.
- Tankard never pages or notifies. The host alerts from metrics and exit codes.

## Decisions
- Shadow is the default. In v1.0.0-rc a dead host freezes an external duty. Tank `main` has a timeout (`fan_external_timeout_s`, [#12](https://github.com/OpenJBOD/tank/pull/12)), but it is off by default and in no release yet; shadow data tunes the curve first.
- Drive mode posts the target every tick as a heartbeat, only while a fresh settings read shows `environment.fan_external_timeout_s` (integer seconds) of at least three poll intervals and at most 300, external control on and a stored calibration. It posts nothing while the shelf is off. Losing any of these after driving leaves one accepted 100% write behind.
- `GET /api/fan/calibrate`, read just before each post, says whether a calibration sweep owns the fan; a write would spoil its result. During a sweep, or when that read fails, drive mode posts nothing and the board returns to its own curve when the timeout ends. Only a board known to have no such timeout still gets the 100% write when the sweep state is unknown, because nothing else would raise its fan.
- The daemon never writes persistent settings; enabling external control is the operator's step. The unit has no `ExecStopPost`: a release there would undo that step on every restart, and the board's timeout covers a stop.
- A loopback listener is the main output, the textfile the alternative. The unit runs as an unprivileged `DynamicUser`, and a listener needs no directory that it shares and can write. A textfile outlives a dead daemon and goes on reporting its last values, while a failed scrape shows at once. The server is `serve.rs` on std only, with no HTTP dependency.
- `metrics.listen` has no authentication or TLS, so an address that is not loopback needs `metrics.listen_beyond_loopback = true`. The unit's `IPAddressDeny=any` blocks loopback too, so the drop-in allows `localhost`; for any other address the operator adds the scraper's own `IPAddressAllow=`.
- Metric names: `openjbod_` for values read from the board, `tankard_` for what tankard derives or observes (scrape state, drive temperatures, fan loop, reboots seen). Every series carries `tank="<name>"`. When the board cannot read its fan controller, `openjbod_fan_valid` is 0 and the other `openjbod_fan_*` series are absent, because the zeros it sends are not readings.
- Required config keys are the ones that guard hardware or data: `tank.url`, `metrics.listen` or `metrics.dir`, `smart.devices` and the fan curve and limits. The rest default safely, and unknown keys are errors. So are a curve that does not end at 100%, a `max_drop_percent` of 0 (the fan would never slow down) and a `smart.timeout_secs` over 30. What is missing on the host is only a `check-config` warning, so a config can be written before the host is ready. `contrib/tankard.example.toml` is the key reference.
- `power.off_guard` is optional because absent means refuse. The host's own rule (for example "refuse while a pool is imported") lives in the guard, not here.
- `tls.insecure_http` defaults to false so plain HTTP needs an explicit opt-in.
- HTTPS trusts one key, not a CA: `tls.pin_sha256` is curl's `sha256//` SPKI pin, checked by a custom rustls verifier that ignores chain, name and dates but still verifies the handshake signature, so the bearer token is sent only to the pinned key. The stock key is generated once per firmware build and shared by every board flashed from it, so the stock pin identifies the firmware, not the board; a per-board key uploaded through the certificates endpoint closes that.
- `tank.url` must be an IP literal, because systemd's `IPAddressAllow=` takes addresses, not names. The per-instance allow list is a drop-in rather than an EnvironmentFile, since systemd expands variables in `Exec*=` lines only.
- Power calls use POST, which Tank already accepts.
- `smartctl -n standby` never spins up a sleeping drive. Standby counts as the curve's lowest temperature; a failed read counts as unknown, and so does every reading older than 120 s. A drive whose last smartctl is still stuck is skipped until that process is gone.
- A powered-off shelf skips smartctl and reports mode `unpowered` with the `min_percent` target.
- Settings writes post the whole `environment` block as read, because the firmware replaces the block it is given. `fan release` is idempotent and confirms by reading back.
- The unit sets no device filter, and so no `ProtectClock=`, which implies one: smartctl has to open the drives.
- sd_notify is about 40 lines on std's `UnixDatagram`, and logging uses std only, to keep the dependency tree small. Dependencies are permissive-licence only (`deny.toml`).
- Tests run the real binary against tank-mock, the client also over pinned HTTPS (`tests/tls.rs`), and compare the metrics text to a golden file. `just contract` checks the mock against the vendored Tank API spec, and `just alerts-test` runs the alert rules through promtool.
