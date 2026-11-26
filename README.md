![hero](hero.svg)

# dunn.dev/tankard

[![pipeline](https://gitlab.com/dunn.dev/tankard/badges/main/pipeline.svg)](https://gitlab.com/dunn.dev/tankard/-/pipelines)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![built with GitLab](https://img.shields.io/badge/built_with-GitLab-fc6d26?logo=gitlab)

A host-side companion daemon and CLI for [OpenJBOD](https://github.com/OpenJBOD) boards running the Tank firmware. It reads a board, writes Prometheus textfile metrics, computes a fan target from drive temperatures, and powers the shelf off only when a host-supplied guard passes. One Rust binary, one systemd instance per board.

Status: milestone 0 skeleton. The client reads `/api/status`; the daemon, fan loop and power commands arrive in v0.1.

## Quickstart

```sh
cargo test --workspace            # client against the in-repo mock
sudo install -m 0755 tankard /usr/bin/
sudo install -m 0644 dist/systemd/tankard@.service dist/systemd/tankard.target /etc/systemd/system/
```

Per board, with `<name>` of your choosing:

1. Write `/etc/tankard/<name>.toml` (see DESIGN.md for the keys) and the token to `/etc/credstore/tankard-<name>.token`.
2. `tankard --tank <name> check-config`, then install the drop-in `tankard --tank <name> check-config --dropin` prints at `/etc/systemd/system/tankard@<name>.service.d/host.conf`.
3. `systemctl enable --now tankard@<name>`.

## More

- [DESIGN.md](DESIGN.md): principles, the N-board systemd template, failsafe, testing, upstream plan, milestones.
- `dist/systemd/`: the template unit, the target and a drop-in example.
- `crates/tank-mock`: the Tank API mock the tests run against.

## Contributing

Issues and changes are welcome on either forge once the repository is public:
GitLab (canonical): https://gitlab.com/dunn.dev/tankard (issues, merge requests)
GitHub (mirror): https://github.com/andrewdunndev/tankard (issues, pull requests)
GitHub pull requests are landed through GitLab; the mirror then marks them merged.

## License

Apache-2.0, matching Tank. See [LICENSE](LICENSE).
