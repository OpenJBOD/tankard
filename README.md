![hero](hero.svg)

# dunn.dev/tankard

[![pipeline](https://gitlab.com/dunn.dev/tankard/badges/main/pipeline.svg)](https://gitlab.com/dunn.dev/tankard/-/pipelines)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![built with GitLab](https://img.shields.io/badge/built_with-GitLab-fc6d26?logo=gitlab)

A host-side companion daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards running the Tank firmware. It reads a board, writes Prometheus textfile metrics, computes a fan target from drive temperatures, and powers the shelf off only when a host-supplied guard passes. One Rust binary, one systemd instance per board.

Status: v0.1 feature set, not yet tagged. v0.1 is shadow mode: it computes and exports the fan target but never writes it, because the board has no host-side watchdog fallback yet, so a dead daemon would leave the fan stuck. [DESIGN.md](DESIGN.md) has the path to actuation.

```sh
tankard --tank <name> status | temp | fan | led [on|off] | power [on|off] | check-config [--dropin]
tankard --tank <name> wait --timeout 120
tankard --tank <name> fan release     # hand fan control back to the board; idempotent
tankard --tank <name> run             # the daemon, normally started by systemd
```

Exit codes: 0 ok, 1 error, 2 usage, 3 power-off refused, 4 wait timed out. Outside systemd, the CLI reads the token from `$CREDENTIALS_DIRECTORY/token`.

## Quickstart

```sh
cargo build --release
sudo install -m 0755 target/release/tankard /usr/bin/   # the unit runs /usr/bin/tankard
sudo install -m 0644 contrib/systemd/tankard@.service contrib/systemd/tankard.target /etc/systemd/system/
```

Per board, with `<name>` of your choosing:

1. Write `/etc/tankard/<name>.toml` (start from `contrib/tankard.example.toml`) and the token to `/etc/credstore/tankard-<name>.token`, mode 600, owned by root. The unit hands it to the daemon with `LoadCredential=`. To mint it, log in to the board, open `/tokens` (or `POST /api/tokens` with `{"label": "tankard"}`), and copy the `id.secret` string. It is shown once.
   ```sh
   sudo install -m 600 /dev/null /etc/credstore/tankard-<name>.token
   sudo sh -c 'cat > /etc/credstore/tankard-<name>.token'   # paste the token, then Ctrl-D
   ```
2. `tankard --tank <name> check-config`, then install the drop-in `tankard --tank <name> check-config --dropin` prints at `/etc/systemd/system/tankard@<name>.service.d/host.conf`.
3. The unit runs as a DynamicUser, so the textfile directory must be writable by a group it joins. Make the directory group-writable (`chgrp metrics dir; chmod 2775 dir`) and add `SupplementaryGroups=metrics` to the drop-in.
4. `systemctl enable --now tankard.target tankard@<name>`. The target is what brings the instances up at boot.

To run a one-shot command outside the daemon, pass the credential the way the unit does:
`systemd-run --pipe --wait -p LoadCredential=token:/etc/credstore/tankard-<name>.token tankard --tank <name> status`

## More

- [DESIGN.md](DESIGN.md): architecture and decisions.
- `contrib/`: the systemd template unit and target, and `tankard.example.toml`, an annotated config.
- `contrib/alerts.yml`: Prometheus rules for a down daemon, a stale textfile, a fan fault and an unreadable drive.
- `crates/tank-mock`: the Tank API mock the tests run against.

## License

Apache-2.0, matching Tank. See [LICENSE](LICENSE).
