# tankard: design

A host-side companion daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards that run the Tank firmware. It reads a board, exports metrics, drives the fan from drive temperatures, and powers the shelf on or off behind a host-supplied guard. It complements Tank and does not replace it: anything that belongs in firmware goes upstream (see Upstream). Apache-2.0, matching Tank. Clean-room: no code from GPL or AGPL fan tools.

## Principles
- Explicit config. One TOML file per board, no auto-discovery. Absent keys are errors, never silent defaults, wherever the key guards hardware or data.
- Fail closed for data, fail hot for hardware. Power-off without a passing guard is refused. Any unknown drive temperature drives the fan to 100%.
- The host owns alerting. tankard exports metrics and exit codes. It never pages, emails or notifies.
- systemd-native. Type=notify, WatchdogSec, LoadCredential, a hardened unit. No PID files, no self-daemonizing, no log files (stderr, with sd-daemon `<N>` level prefixes).
- One process per board. There is no multi-board process and no shared state between instances.

## Many boards: a systemd template
`tankard@<name>.service` is one board. Everything per board hangs off `<name>` (`[a-z0-9][a-z0-9_-]*`):
- Config: `/etc/tankard/<name>.toml`. CLI: `tankard --tank <name> <cmd>`, or `-c <path>` (the name is then the file stem unless `--tank` is also given).
- Token: `LoadCredential=token:/etc/credstore/tankard-%i.token`. The daemon always reads `$CREDENTIALS_DIRECTORY/token`, so the credential name is the same in every instance and only the source path varies. `LoadCredentialEncrypted=` (systemd-creds) is a drop-in swap for hosts with a TPM or host key.
- Metrics: `tankard-<name>.prom` in `metrics.dir`, with `tank="<name>"` on every series, so a shared textfile directory and one dashboard cover all boards.
- Network: `IPAddressDeny=any` in the template. The per-instance `IPAddressAllow=` and `ReadWritePaths=` live in a drop-in the host installs at `/etc/systemd/system/tankard@<name>.service.d/host.conf`. `tankard --tank <name> check-config --dropin` prints it from the config, so the allowed address cannot drift from `tank.url`. systemd takes addresses, not names, so `tank.url` must use an IP literal (validated).
- Why a drop-in and not an EnvironmentFile: systemd expands environment variables in `Exec*=` lines only, not in resource-control settings such as `IPAddressAllow=`.
- Grouping: every instance is `PartOf=` and `WantedBy=tankard.target`. `systemctl enable tankard@<name>` adds a board and `systemctl restart tankard.target` acts on all of them.
- Stop: `ExecStopPost=/usr/bin/tankard --tank %i fan release`, per instance.

Unit sketch: `Type=notify`, `WatchdogSec=60`, `Restart=on-failure`, `DynamicUser=yes`, `SupplementaryGroups=disk`, `AmbientCapabilities=CAP_SYS_RAWIO` (smartctl pass-through, to be confirmed in the lab), `ProtectSystem=strict`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`, `SystemCallFilter=@system-service`, `NoNewPrivileges=yes`, `MemoryDenyWriteExecute=yes`. The dynamic user must be able to write `metrics.dir`, for example through `SupplementaryGroups=` in the host drop-in. Units live in `dist/systemd/`.

## Scope
v0.1:
- Typed client for the whole Tank API in api.md: auth, tokens, device_info, status, led, power, temp, fan, fan/set, fan/calibrate, settings get/post/backup/restore, users, certificates, firmware. Bearer token only, never cookies. Every type is lenient on unknown fields and strict on the fields we read.
- CLI one-shots: `status`, `temp`, `fan`, `power [on|off]`, `led`, `check-config`, and `wait --powered --timeout`. Admin endpoints (restore, firmware, users, tokens, certificates) are typed in the library but not wired to the CLI until someone needs them.
- Daemon (`tankard run`): polls Tank every 10s and smartctl every 60s, writes metrics, and runs the fan loop in shadow mode. In shadow mode it computes and exports the target duty and writes nothing to the board.
- Power: power changes come from the CLI only. The daemon never changes power on its own. `power off` runs `power.off_guard`, an argv array. Only exit 0 within `power.guard_timeout_secs` allows the off. A nonzero exit, a signal, a timeout, a spawn failure or a missing key all refuse it with exit 3. A host guard, for example "refuse while any pool on the shelf is imported", lives in the host's config, not here. Power calls always use POST, which Tank already accepts.

Later: fan actuation (v0.2, gated, see Failsafe). Tank-side token roles once upstream has them. Publishing to crates.io once the repo is public.

Metrics: a Prometheus textfile per instance, not a /metrics listener. Hosts that already collect node_exporter textfiles (directly, or via an agent such as Alloy) pick it up with no new port, firewall rule or scrape job, and tankard needs no HTTP server dependency. Writes are atomic (temp file plus rename), and every write carries `openjbod_last_poll_timestamp_seconds` and `openjbod_up` so the host can alert on staleness. Board metrics keep the `openjbod_` prefix. Fan-loop metrics are `openjbod_fan_input_celsius{device}`, `openjbod_fan_target_percent` and `openjbod_fan_mode{mode}`.

Drive temperatures: `smartctl --json -n standby -A <dev>` for each configured `/dev/disk/by-id` glob. `-n standby` means polling never spins up a sleeping drive. A drive in standby counts as cool. A failed or unparseable read counts as unknown.

## Failsafe
Today's firmware has no external-control timeout. With `use_external_fan_control=true`, Tank skips all PWM logic, and the duty stays wherever the last `/api/fan/set` left it. After a Tank reboot it sits at the init value of 25% until someone writes again.
- Clean stop (SIGTERM): the daemon releases control by a read-modify-write of the whole `environment` settings block with external control off. POST replaces the whole block, so a partial write would clobber other fields. Tank then resumes its own curve, and the daemon exits 0.
- Crash or watchdog kill: `ExecStopPost` runs the same release as a separate process, and it is idempotent. `Restart=on-failure` takes control back after `RestartSec`. A hung loop misses `WATCHDOG=1`, systemd kills it, and `ExecStopPost` runs.
- Host hang or host power loss: nothing on the host can act. First mitigation, the duty floor: the loop never commands less than Tank's own curve would choose at the current board temperature, so a frozen duty is never quieter than stock. Second, the daemon re-asserts its duty whenever Tank's uptime goes backwards. The real fix is the upstream watchdog.
- v0.1 ships the fan loop in shadow mode only. v0.2 adds `fan.mode = "actuate"`, and the daemon refuses it unless the firmware advertises the watchdog (the `fan_external_timeout_ms` key appears in GET /api/settings). Older firmware needs an explicit `fan.allow_without_firmware_watchdog = true`, and a warning metric shows while it is set. Shadow data also tunes the curve before anything is written to hardware.
- Curve: piecewise linear over the hottest known drive. Config validation requires monotonic points. Hysteresis is a temperature deadband, decreases are rate-limited, and the result is clamped to `[max(min_percent, tank_curve), 100]`. Any unknown input gives 100%.

## Layout and dependencies
Cargo workspace. `crates/tankard` (lib + bin: client, config, metrics, notify, cli; later fan, smart, guard). `crates/tank-mock` (publish = false). Edition 2024. `rust-toolchain.toml` pins the channel and Renovate bumps it. `rust-version` equals the pinned channel: this is a binary, and a floor no CI job checks would be a false claim.

Runtime dependencies, each justified:
- ureq with rustls: blocking HTTPS, so no async runtime is needed per board. The TLS pin uses a custom rustls verifier that checks the SPKI sha256 against `tls.pin_sha256`. Plain HTTP needs an explicit `tls.insecure_http = true`.
- serde and serde_json: the API types and smartctl's JSON. toml: the config file. clap (derive): help text and completions.

sd_notify is about 40 lines on std's UnixDatagram, so it needs no crate. Logging and errors use std only. Dev dependency: proptest (from v0.1). `deny.toml` allows only permissive licences.

CI uses the dunn.dev/pipeline catalog at `@4`: reference-check, rust-lint, rust-build (with `cargo test --workspace`), rust-audit and osv-verdict on every MR. A tag runs rust-release-binary, rust-sbom, slsa-attest and release-create. Releases are annotated `vX.Y.Z` tags with a CHANGELOG entry. github-release and rust-crates-publish are added when the repo goes public.

## Testing and the mock
- tank-mock is a stateful Tank model on std::net. It models power, duty (25% at boot), uptime and bearer auth, and logs every request for tests to assert on. v0.1 adds a rustls listener with a checked-in test certificate, the whole `environment` block on POST, external mode, POST-only power and the watchdog as options, and a `/_mock/` control path that injects faults: reboot, latency, 500s, dropped connections, a silent board.
- Integration tests start the mock and run the real binary, per instance. Required cases: clean stop releases control. `kill -9` followed by ExecStopPost releases. A Tank reboot gets a re-assert. A guard that exits 1, times out or is missing refuses power-off, and the mock log shows no power call. Shadow mode makes zero writes. Unrelated environment fields survive a release. Two instances against two mocks never cross metrics or writes.
- A fake smartctl reads JSON fixtures, scrubbed of model, serial, WWN and firmware before commit, as are board captures (serial, MAC, IP).
- Table tests cover the curve edges. proptest covers the invariants: output within [floor, 100], monotone in temperature, never below Tank's curve, unknown input gives 100, bounded noise does not oscillate.
- Metrics output is checked against a golden file. The sd_notify test listens on a UnixDatagram, so CI needs no systemd. A test pins the shipped unit properties.

## Upstream (OpenJBOD/tank)
Each item is reviewed before it is filed. Tank has a single maintainer, so patches stay small.
1. PR: the full Apache-2.0 LICENSE text.
2. PR: make /api/power/on and /off POST-only, and fix the "/off switches on" doc line. tankard already uses POST.
3. Issue first, offering a PR: an external-control watchdog. A `fan_external_timeout_ms` setting (0 = off) reverts to the auto curve after that long without a set, and /api/fan reports the time since the last set. The fan controller chip's own watchdog is an alternative. tankard detects the key, and without it the board stays in shadow mode unless overridden.
4. Discussion: per-token roles (read, fan, power, admin). tankard accepts separate `read` and `control` credentials; on firmware without roles both can be the same token.

## Milestones
| M | Lands | Done when |
|---|---|---|
| 0 | Private repo, skeleton | reference-check ok; pipeline green; mock round-trip test; full LICENSE |
| 1 | v0.1.0 | Typed client; CLI; daemon with textfile metrics and shadow fan; guarded power-off; every case above green in CI; signed release with SBOM and provenance |
| 2 | Host adoption | Pinned, verified binary; hardened unit replaces ad-hoc scripts; guard refusal witnessed; 7 days of continuous metrics |
| 3 | Upstream | Items 1 to 3 merged or declined on record; watchdog firmware on a bench board |
| 4 | v0.2.0 | Actuation behind watchdog detection; kill -9, SIGSTOP, board reboot and unreachable-board tests green |
| 5 | Public | Visibility flipped, GitHub mirror, crates.io |
