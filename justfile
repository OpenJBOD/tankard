set shell := ["bash", "-euo", "pipefail", "-c"]

spec := "spec/tank-openapi.yaml"
checks := "not_a_server_error,status_code_conformance,content_type_conformance,response_headers_conformance,response_schema_conformance"

default:
    @just --list

# Re-vendor the spec from a local tank clone at a ref and rewrite the header.
spec-vendor tank_dir ref:
    #!/usr/bin/env bash
    set -euo pipefail
    sha=$(git -C "{{tank_dir}}" rev-parse "{{ref}}")
    {
      echo "# Vendored from https://github.com/OpenJBOD/tank (openapi.yaml)"
      echo "# ref: {{ref}}"
      echo "# sha: $sha"
      echo "# Re-vendor with: just spec-vendor <tank_dir> <ref>"
      git -C "{{tank_dir}}" show "{{ref}}:openapi.yaml"
    } > {{spec}}.new
    mv {{spec}}.new {{spec}}

# Lint the vendored spec.
spec-lint:
    redocly lint {{spec}}

# Test the example alert rules.
alerts-test:
    promtool test rules contrib/alerts.test.yml

# Run the contract tester against tank-mock on a free loopback port.
contract:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -q -p tank-mock
    out=$(mktemp)
    cargo run -q -p tank-mock >"$out" &
    pid=$!
    trap 'kill "$pid" 2>/dev/null || true; rm -f "$out"' EXIT
    for _ in $(seq 50); do [ -s "$out" ] && break; sleep 0.1; done
    url=$(head -n1 "$out")
    [ -n "$url" ] || { echo "tank-mock did not start" >&2; exit 1; }
    st run {{spec}} --url "$url" -H "Authorization: Bearer contract-token" \
      --checks {{checks}} --phases examples,coverage,fuzzing --max-examples 25 --workers 1

# GET-only contract check of a real board; token from TANK_TOKEN. Never prints bodies.
contract-live url:
    #!/usr/bin/env bash
    set -euo pipefail
    : "${TANK_TOKEN:?set TANK_TOKEN}"
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    set +e
    st run {{spec}} --url "{{url}}" -H "Authorization: Bearer ${TANK_TOKEN}" \
      --include-method GET \
      --exclude-path /api/settings/backup --exclude-path /api/tokens --exclude-path /api/users \
      --checks {{checks}} --phases examples,coverage --max-examples 1 --workers 1 \
      --output-sanitize true --no-color >"$log" 2>&1
    rc=$?
    set -e
    # Pass/fail per operation and failing schema path only: drop everything else
    # (response bodies, headers, request echoes).
    grep -E '^ *(GET /|(✅|❌|✘|✓)|.*(Schema path|Schema location|Path to value|Check:|\[[A-Za-z_]+\])|SUMMARY|.*(passed|failed))' "$log" \
      | grep -viE 'authorization|bearer|payload|body|token' || true
    exit "$rc"
