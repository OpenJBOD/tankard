# Changelog

## 0.1.0-rc.4 - 2026-12-31
The daemon can now set the fan from the drive temperatures, if you turn that on. By default it still only exports the target. First release from the OpenJBOD organization.

- tankard moved to https://github.com/OpenJBOD/tankard. Releases are built by GitHub Actions and carry a GitHub build attestation instead of a cosign bundle; releases up to 0.1.0-rc.3 stay at https://gitlab.com/dunn.dev/tankard.
- feat: `fan.mode = "drive"` (default `shadow`): posts the fan target each tick while the board advertises `fan_external_timeout_s`, has external control on, a stored calibration and no calibration running; `tankard_fan_driving` shows whether it took. `tankard_fan_held_without_timeout` is 1 when external control is on and the board will not end it by itself. `contrib/alerts.yml` has a rule for each.
- Drive mode was tested on one real board with one fan, 10% to 40% and back, on a development build of Tank and with made-up drive temperatures: when tankard was killed at 20%, the board returned to its own 10% within its 30 s timeout. Not yet on a full shelf.
- fix: the board's minimum drive and calibrated minimum spin are part of the floor; in drive mode a missing one gives 100%.

## 0.1.0-rc.3 - 2026-12-29
The CLI can read, compare and set the fan curve that the board runs on its own. The daemon is still in shadow mode: it never sets the fan. `fan apply` was tested on one real board with one fan, 10% to 20% and back, on a development build of Tank; not yet on a full shelf.

- feat: `[tank.environment]` declares the board's own fan settings: `fan_curve`, `fan_hysteresis_percent`, `fan_update_interval_ms`, `primary_temp_source` and `fan_external_timeout_s`. `fan diff` shows how the board differs (exit 5), or the board's settings as config text when nothing is declared, and never writes. `fan apply` says what the fan will do, asks, writes the difference and reads it back, or sends nothing with exit 3; `--yes` skips the question but no refusal. The board's curve reads the board's probe, not the drives, and a new curve changes the fan speed at once with no ramp. The daemon still cannot write settings.
- change: `fan release` sends only `use_external_fan_control` instead of the whole block, so it cannot undo another client's change. Stop a drive-mode daemon before it.
- fix: a read whose connection the board closed is tried once more on a new one. The board drops a connection after 10 s without a request, as long as the poll interval, so another client that kept it busy made a poll fail with `Peer disconnected`. Writes are never retried. The daemon now feeds the systemd watchdog after each board read, so slow retries do not stop it.
- fix: text from the board is cut at 200 characters and loses control characters before `status`, `temp` and `fan` print it, so a hostile board cannot steer the terminal or fake a line.
- fix: tank-mock merges a settings POST as the firmware does. It and the docs said that the firmware replaces the block.

## 0.1.0-rc.2 - 2026-12-25
Metrics over a loopback port, so the unprivileged systemd unit needs no shared directory. The daemon is still in shadow mode: it never sets the fan. Tested on a Debian 13 virtual machine under the shipped unit, with a stand-in board and an emulated drive; not yet with a real board or drive.

- feat: `metrics.listen` serves `GET /metrics` for Prometheus, for example on `127.0.0.1:10070`. `metrics.dir` is now optional; set one of them or both. An address that is not loopback needs `metrics.listen_beyond_loopback = true`.
- `check-config --dropin` allows `localhost` when the listener is on loopback, and prints `ReadWritePaths=` only when `metrics.dir` is set. Run it again after a change to `[metrics]`.
- The example config and the README install steps use the listener. The textfile directory is the documented alternative.
- `contrib/alerts.yml`: `TankardScrapeFailed` for a failed scrape of the job `tankard`, and wording that fits both outputs.
- docs: the README install steps, corrected after a first install on a clean Debian 13 machine. They name `git` and `cosign`, use `sudo journalctl`, and say how to apply a config change.

## 0.1.0-rc.1 - 2026-12-22
First pre-release. The daemon is in shadow mode: it never sets the fan. Tested against tank-mock, not yet on a systemd host.

- fix: a board with no working temperature probe answers 0 C; the daemon took that as a cold board. It is now unknown, which makes the target 100%.
- fix: the systemd unit no longer sets `ProtectClock=`, which kept smartctl from opening any drive.
- fix: Tank v1.0.0-rc works: `fan` failed there because it sends no `control` or `tach_valid`. `fan` leaves out mode and board target on that firmware.
- fix: an unreadable fan controller is no longer exported as 0 rpm with no fault. `openjbod_fan_valid` is 0, the other `openjbod_fan_*` series are absent, and `status` prints `fan unreadable`.
- fix: errors show the HTTP status and the board's own text. The daemon logs a failed board or drive read with its reason, once per change.
- fix: the daemon exits at startup if it cannot write `metrics.dir`, instead of reporting ready. It reports ready after that check, before the first poll.
- fix: smartctl runs on its own thread, so a slow or stuck drive no longer stops the polling or trips the systemd watchdog. A stuck drive is skipped, and drive temperatures older than 120 s count as unknown (target 100%).
- config: `fan.curve` must end at 100%, `fan.max_drop_percent` must be 1 or more, and `smart.timeout_secs` at most 30.
- `check-config` warns, still with exit 0, about an unset or missing guard, missing smartctl, a missing metrics directory and a drive pattern with no match. The example config no longer sets `power.off_guard`.
- fix: an unrecognised power state is unknown, not off: the daemon keeps polling smartctl and drives the fan as it does when the status read fails, instead of the unpowered mode.
- remove the unused `users` read; the firmware's user list is an id-keyed object the client never parsed.
- fix: read the power state from `state` in `GET /api/power`; the upstream api.md documents a `powered_on` key the firmware never sends.
- v0.1: typed client, CLI one-shots (`status`, `temp`, `fan`, `power`, `led`, `check-config`, `wait`), guarded `power off`, `fan release`, the daemon (board and smartctl polling, atomic textfile metrics, shadow fan loop, sd_notify), config validation, systemd template, and tank-mock.
- HTTPS with SPKI pinning: `tls.pin_sha256` (curl `--pinnedpubkey` form) is required for https urls; `tank-mock` can serve TLS.
- Metrics: `openjbod_fan_tach_valid` gauge from `/api/fan` `tach_valid` (absent when that read fails or the firmware does not send it), so a fan-fault alert can ignore boards with no tach wired.
- Metrics: `openjbod_info{firmware_version,build}` gauge from `/api/device_info`, read once and again after a reboot (absent when the read fails).
- `wait` keeps retrying a failed power read until the deadline, except a rejected token (401), which exits 1 at once.
- `contrib/alerts.yml`: Prometheus rules for `tankard_up`, a stale textfile, a stopped or faulty fan, an unreadable fan controller and drive reads. The fan alert is silent for a tach that was never wired and for a powered-off shelf, and clears by itself after 7 days. `contrib/alerts-absent.yml` covers a board that never reported. CI tests both with promtool.
