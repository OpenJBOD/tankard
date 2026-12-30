![hero](hero.svg)

# dunn.dev/tankard

[![pipeline](https://gitlab.com/dunn.dev/tankard/badges/main/pipeline.svg)](https://gitlab.com/dunn.dev/tankard/-/pipelines)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![built with GitLab](https://img.shields.io/badge/built_with-GitLab-fc6d26?logo=gitlab)

A Linux daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards running the [Tank](https://github.com/OpenJBOD/tank) firmware. It reads the board and the shelf's drives, serves Prometheus metrics, works out the fan speed the drives need, and powers the shelf off only when a check you supply passes. One Rust binary, one systemd instance per board.

```console
$ tankard --tank shelf-a status
tank shelf-a: power on fan 40% 1200 rpm uptime 3601s
$ curl -s http://127.0.0.1:10070/metrics | grep -v '^#'
tankard_up{tank="shelf-a"} 1
openjbod_fan_rpm{tank="shelf-a"} 1200
tankard_drive_temp_celsius{tank="shelf-a",device="ata-D1"} 36
tankard_fan_target_percent{tank="shelf-a"} 42
...
```

**Status: early, pre-releases only.** There are two ways to control the fan:

- The CLI can [store a fan curve on the board](#the-boards-own-fan-curve), which the board then runs by itself. That has been tested on one real board with one fan.
- The daemon can set the fan from the drive temperatures. By default it does not: in shadow mode it only exports the fan target. `fan.mode = "drive"` sets the fan, and is refused unless the board takes the fan back from a silent host; otherwise a daemon that dies would leave the fan stuck at its last speed. Tank `main` can do that ([#12](https://github.com/OpenJBOD/tank/pull/12)), but it is off by default and in no release yet. Drive mode has turned one real fan on one board, from 10% to 40% and back, on a development build of Tank and with made-up drive temperatures; not yet a full shelf.

In drive mode, after a drive is pulled while the shelf is on, the fan holds 100% until the drive is back, the shelf is power cycled or the daemon restarts. `fan apply` refuses while external fan control is on, so store `fan_external_timeout_s` with it before you turn that on. [DESIGN.md](DESIGN.md) has all the conditions.

## Requirements

- Linux with systemd, and `smartmontools`.
- Prometheus on the same host, to scrape a loopback port. If you already run node_exporter, a [textfile](#textfile-instead-of-a-port) works too.
- For the install steps, `git`, `curl`, `openssl` and [cosign](https://docs.sigstore.dev/cosign/system_config/installation/). On Debian 13: `sudo apt install git curl openssl cosign`.
- For the released x86-64 binary, glibc 2.39 or newer (Debian 13, Ubuntu 24.04, RHEL 10, current Fedora). To build from source, Rust 1.100 or newer.
- A board with one of these firmwares:

| Tank firmware | Works |
|---|---|
| `main`, checked at `5a8ec11` | yes |
| v1.0.0-rc | shadow mode only, without fan mode, board target and tach validity |
| v0.9.9 and older, MicroPython | no, they have no API tokens |

v1.0.0-rc and `main` both call themselves 1.0.0; the `build` label of `openjbod_info` tells them apart. Both have a bug that can hang the board right after a reboot until power is cut; the fix is proposed in [#20](https://github.com/OpenJBOD/tank/pull/20).

On Unraid, use the [Unraid plugin](https://github.com/pcs3rd/unraid-openjbod-stats) instead.

## Install

Run all the steps in one shell: later ones use `$name` and the cloned directory.

1. Download the binary, or build it with `cargo build --release`. Take the newest tag from the [releases page](https://gitlab.com/dunn.dev/tankard/-/releases), and `linux-arm64` on ARM.
   ```sh
   v=v0.1.0-rc.3 f=tankard-linux-amd64
   git clone --branch $v https://gitlab.com/dunn.dev/tankard && cd tankard
   for s in "" .sha256 .bundle; do
     curl -fLO "https://gitlab.com/api/v4/projects/89471377/packages/generic/tankard/$v/$f$s"
   done
   sha256sum -c $f.sha256
   cosign verify-blob $f --bundle $f.bundle --insecure-ignore-tlog=true \
     --key https://gitlab.com/dunn.dev/pipeline/-/raw/main/containers/estate.pub
   sudo install -m 0755 $f /usr/bin/tankard
   ```
   Then install the units and create the directories.
   ```sh
   sudo install -m 0644 contrib/systemd/tankard@.service contrib/systemd/tankard.target /etc/systemd/system/
   sudo install -d /etc/tankard
   sudo install -d -m 0700 /etc/credstore
   ```
2. For each board, pick a name and edit its config: the board address and key pin, the drives in this shelf, and the metrics port. Each board needs its own port: 10070 for the first, 10071 for the second, and so on. The example drive pattern also matches the host's own disks.
   ```sh
   name=shelf-a
   sudo install -m 0644 contrib/tankard.example.toml /etc/tankard/$name.toml
   sudoedit /etc/tankard/$name.toml
   ```
3. Create an API token on the board's `/tokens` page. It is shown once. Paste it here, then press Enter and Ctrl-D.
   ```sh
   sudo install -m 0600 /dev/null /etc/credstore/tankard-$name.token
   sudo tee /etc/credstore/tankard-$name.token >/dev/null
   ```
4. Check the config, which also warns about anything missing on this host. Then write the systemd drop-in.
   ```sh
   tankard --tank $name check-config
   sudo install -d /etc/systemd/system/tankard@$name.service.d
   tankard --tank $name check-config --dropin |
     sudo tee /etc/systemd/system/tankard@$name.service.d/host.conf
   ```
5. Start it, wait about ten seconds, and look at the result.
   ```sh
   sudo systemctl enable --now tankard.target tankard@$name
   curl -s http://127.0.0.1:10070/metrics
   ```
   `tankard_up` and every `tankard_drive_read_ok` should be 1. If not, `sudo journalctl -u tankard@$name` says why.
6. Add the job to `prometheus.yml`, with one target per board, and reload Prometheus. The [alert rules](contrib/alerts.yml) use this job name.
   ```yaml
   scrape_configs:
     - job_name: tankard
       static_configs:
         - targets: ["127.0.0.1:10070"]
   ```

Any local user can read the port. The metrics hold no token, password or key, but drive names include serial numbers. An address that is not loopback is refused unless you set `metrics.listen_beyond_loopback = true`; the port has no login and no TLS. The systemd unit then still blocks every scraper until you add an `IPAddressAllow=` line for its address to the drop-in, `localhost` included.

After a change to the config, repeat step 4, then `sudo systemctl daemon-reload` and `sudo systemctl restart tankard@$name`.

### Textfile instead of a port

If node_exporter already runs with a textfile directory (`--collector.textfile.directory`), tankard can write `tankard-<name>.prom` there. Debian's `prometheus-node-exporter` package uses `/var/lib/prometheus/node-exporter`.

1. Let a group write to the directory. If another group already does, use that one below instead of `metrics`.
   ```sh
   dir=/var/lib/metrics
   sudo groupadd --system --force metrics
   sudo install -d -m 2775 -g metrics $dir
   ```
2. In the config, replace `listen` with `dir`, set to that directory. Both together also work.
3. In step 4 above, add the group to the drop-in:
   ```sh
   { tankard --tank $name check-config --dropin; echo SupplementaryGroups=metrics; } |
     sudo tee /etc/systemd/system/tankard@$name.service.d/host.conf
   ```
4. Skip the `curl` in step 5 and all of step 6. Check that node_exporter serves the file. If this prints nothing, it reads another directory.
   ```sh
   curl -s http://localhost:9100/metrics | grep ^tankard_up
   ```

## Commands

```sh
tankard --tank <name> status | temp | fan | led [on|off] | power [on|off] | check-config [--dropin]
tankard --tank <name> wait --timeout 120   # until the shelf is powered
tankard --tank <name> fan diff             # how the board's fan settings differ from the config
tankard --tank <name> fan apply [--yes]    # ask, write them to the board and read them back
tankard --tank <name> fan release          # hand fan control back to the board
tankard --tank <name> run                  # the daemon, normally started by systemd
```

All but `check-config` need the token, so run them the way the unit does:

```sh
sudo systemd-run --pipe --wait -p LoadCredential=token:/etc/credstore/tankard-$name.token \
  /usr/bin/tankard --tank $name status
```

`power off` is refused until you set `power.off_guard` to a script of your own that exits 0 only when the shelf may lose power, for example when no pool on it is imported.

Exit codes: 0 ok, 1 error (also a token rejected during `wait`), 2 usage, 3 `power off` or `fan apply` refused, or `fan apply` not confirmed, with nothing sent, 4 `wait` timed out, 5 `fan diff` found a difference.

### The board's own fan curve

The board runs a fan curve of its own and needs no host for it. It follows the board's temperature probe, onboard or on the header, **not the drives**. Declare it in the config; a key you leave out is neither compared nor written.

```toml
[tank.environment]
fan_curve = [[25.0, 30.0], [35.0, 40.0], [40.0, 55.0], [45.0, 75.0], [50.0, 100.0]]
fan_hysteresis_percent = 5
```

With nothing declared, `fan diff` prints the settings the board has now, ready to paste into the config. Otherwise it shows what differs and warns about anything `fan apply` would refuse. `fan apply` prints the old values and whether the fan will speed up, slow down or stay about the same, then asks. Only `yes` goes on: it reads the board again, stops if anything shown has changed, writes the difference once and reads it back. `--yes` skips the question, not the checks below; without a terminal and without `--yes` nothing is sent. **The fan changes to the new speed at once, up or down, with no ramp**, so keep clear of the fans. Exit 1 after a write means the board may be partly changed: run `fan diff`.

`fan apply` refuses, and has no flag to override, when:

- the curve starts at 0%, which stops the fans, or below the board's minimum drive or calibrated minimum spin, or not above the hysteresis;
- the board has no stored fan calibration, or one may be running;
- external fan control is on, so the curve would not run;
- the chosen probe gives no reading;
- the firmware lacks a declared key. v1.0.0-rc is always refused, because it has no calibration.

To take the fan back from a host, first stop whatever sets it, a tankard daemon in drive mode included. Then run `fan release`, then `fan apply`. A daemon that is still running may answer the release with full speed.

## More

- [contrib/alerts.yml](contrib/alerts.yml): Prometheus rules for a board that does not answer, a stopped daemon or failed scrape, a stopped or faulty fan, an unreadable fan controller or drive, a drive mode that is not driving, and a fan that can stay at an old duty.
- [contrib/alerts-absent.yml](contrib/alerts-absent.yml): a rule for a board that never reported. Copy it once per board and set the name.
- [contrib/tankard.example.toml](contrib/tankard.example.toml): every config key.
- [DESIGN.md](DESIGN.md): architecture and decisions.
- [SECURITY.md](SECURITY.md): how to report a vulnerability.

## License

Apache-2.0, matching Tank. See [LICENSE](LICENSE).
