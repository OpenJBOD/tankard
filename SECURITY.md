# Security

tankard holds an API token for the board, reads drives through smartctl, and
can power off a disk shelf. This document says how to report a problem and what
is in scope.

## Reporting a vulnerability

Use [Report a vulnerability](https://github.com/OpenJBOD/tankard/security/advisories/new), or email
**andrew@dunn.dev** with the subject line `[SECURITY] tankard`. Include:

- The version affected (commit SHA or tag).
- A description of the issue and its impact.
- Steps to reproduce, where applicable.
- Whether you intend to disclose publicly, and any timeline you prefer.

I will acknowledge receipt within seven days, then aim to ship a fix or agree a
disclosure date within thirty days. Please do not open a public issue first.

## In scope

- Leaking the API token through logs, errors, metrics or process arguments, or
  sending it over HTTPS to a server without the pinned key.
- Powering off the shelf when `power.off_guard` did not exit 0 in time.
- The daemon writing to the board while in shadow mode.
- Code execution on the host through a board reply or smartctl output.

## Out of scope

- Vulnerabilities in the Tank firmware or smartmontools. Report those to their
  maintainers.
- Plain HTTP with `tls.insecure_http = true`, which sends the token in the
  clear. It is off by default.
- The TLS key that stock firmware images share. Upload a certificate of your own
  to the board, then pin that key.
- Issues that need an attacker who already controls the host or the config file.
- Theoretical issues without a concrete attack path.
