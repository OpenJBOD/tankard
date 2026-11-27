# tankard: design

A host-side daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards running the Tank firmware. v0.1 is shadow mode: it reads the board and drives, exports metrics, and computes the fan target but never writes it. Power changes come from the CLI only, behind a guard. Apache-2.0, matching Tank; clean-room, with no code from GPL or AGPL fan tools.

## Architecture
- One Cargo workspace. `crates/tankard` is a lib plus bin (client, config, fan, smart, guard, metrics, daemon, cli). `crates/tank-mock` is a stateful Tank model for tests (`publish = false`).
- One process per board, `tankard@<name>.service`. Everything per board hangs off `<name>`: `/etc/tankard/<name>.toml`, `LoadCredential=` of the token, `tankard-<name>.prom`, and a host drop-in from `check-config --dropin`.
- The daemon polls the board every 10 s and smartctl every 60 s, computes the fan target, and writes a Prometheus textfile atomically (temp file, then rename).
- The daemon holds a `client::Reader`, which has no write methods, so a write from the daemon fails to compile.
- The client is typed for the whole Tank API, bearer token only, never cookies. Types are lenient on unknown fields and strict on fields we read.

## Invariants
- Fail closed for data, fail hot for hardware. Any unknown drive temperature gives a 100% target.
- `power off` runs `power.off_guard` first. Only exit 0 within the timeout allows the off; a nonzero exit, signal, timeout, spawn failure, bad config or absent guard refuses with exit 3 and never contacts the board.
- The guard runs in its own process group with a bounded wait, and the group is killed with a POSIX `kill -s KILL -- -PID` after exit or timeout, so a leftover child cannot hang the call.
- The guard path must be absolute (no PATH lookup); the same holds for the smartctl path.
- The target is clamped to `[max(min_percent, board curve at the board temperature), 100]`, so it is never quieter than stock. An unknown board curve gives 100%.
- Tankard never pages or notifies. The host alerts from metrics and exit codes.

## Decisions
- Shadow only in v0.1. Tank has no external-control timeout, so a dead host would freeze an external duty; shadow data tunes the curve first. The unit therefore has no `ExecStopPost` and a stop needs no release.
- Textfile metrics, not a listener. Hosts with a textfile collector need no new port, firewall rule or scrape job, and no HTTP server dependency.
- Metric names: `openjbod_` for values read from the board, `tankard_` for what tankard derives or observes (scrape state, drive temperatures, fan loop, reboots seen). Every series carries `tank="<name>"`.
- Required config keys are the ones that guard hardware or data: `tank.url`, `metrics.dir`, `smart.devices` and the fan curve and limits. The rest default safely, and unknown keys are errors. `contrib/tankard.example.toml` is the key reference.
- `power.off_guard` is optional because absent means refuse. The host's own rule (for example "refuse while a pool is imported") lives in the guard, not here.
- `tls.insecure_http` defaults to false so plain HTTP needs an explicit opt-in.
- HTTPS trusts one key, not a CA: `tls.pin_sha256` is curl's `sha256//` SPKI pin, checked by a custom rustls verifier that ignores chain, name and dates but still verifies the handshake signature, so the bearer token is sent only to the pinned key. The stock key is generated once per firmware build and shared by every board flashed from it, so the stock pin identifies the firmware, not the board; a per-board key uploaded through the certificates endpoint closes that.
- `tank.url` must be an IP literal, because systemd's `IPAddressAllow=` takes addresses, not names. The per-instance allow list is a drop-in rather than an EnvironmentFile, since systemd expands variables in `Exec*=` lines only.
- Power calls use POST, which Tank already accepts.
- `smartctl -n standby` never spins up a sleeping drive. Standby counts as the curve's lowest temperature; a failed read counts as unknown.
- A powered-off shelf skips smartctl and reports mode `unpowered` with the `min_percent` target.
- Settings writes post the whole `environment` block as read, because the firmware replaces the block it is given. `fan release` is idempotent and confirms by reading back.
- sd_notify is about 40 lines on std's `UnixDatagram`, and logging uses std only, to keep the dependency tree small. Dependencies are permissive-licence only (`deny.toml`).
- Tests run the real binary against tank-mock and compare metrics to a golden file. The mock serves plain HTTP only; `tests/tls.rs` covers the HTTPS path with 7 tests.
