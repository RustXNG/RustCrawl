#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "usage: $0 <image> <expected-version>" >&2
    exit 2
fi

IMAGE="$1"
EXPECTED_VERSION="$2"
CONTAINER="rustcrawl-smoke-$$"

cleanup() {
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
}
trap cleanup EXIT

if ! help_out="$(docker run --rm "$IMAGE" --help 2>&1)"; then
    echo "--help failed:" >&2
    echo "$help_out" >&2
    exit 1
fi
escaped_version="${EXPECTED_VERSION//./\\.}"
if ! grep -Eq "^rustcrawl ${escaped_version}([^0-9A-Za-z.-]|$)" <<<"$help_out"; then
    echo "expected version ${EXPECTED_VERSION} in --help output, got:" >&2
    echo "$help_out" >&2
    exit 1
fi

docker run -d --name "$CONTAINER" -p 127.0.0.1::8080 "$IMAGE" >/dev/null
port_map="$(docker port "$CONTAINER" 8080/tcp | head -n 1)"
port="${port_map##*:}"
if [ -z "$port" ]; then
    echo "failed to resolve mapped port for 8080/tcp" >&2
    docker logs "$CONTAINER" >&2 || true
    exit 1
fi

url="http://127.0.0.1:${port}/health"
body=""
for _ in $(seq 1 30); do
    if body="$(curl -fsS --max-time 2 "$url" 2>/dev/null)"; then
        break
    fi
    if ! docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null | grep -qx true; then
        echo "container exited before becoming healthy" >&2
        docker logs "$CONTAINER" >&2 || true
        exit 1
    fi
    sleep 0.5
done

if [ -z "$body" ]; then
    echo "timed out waiting for ${url}" >&2
    docker logs "$CONTAINER" >&2 || true
    exit 1
fi

python3 - "$body" "$EXPECTED_VERSION" <<'PY'
import json
import sys

payload = json.loads(sys.argv[1])
expected = sys.argv[2]
assert payload.get("status") == "ok", f"unexpected status: {payload!r}"
assert payload.get("version") == expected, f"version mismatch: {payload.get('version')!r} != {expected!r}"
assert payload.get("native_active") is True, f"expected native_active=True, got: {payload.get('native_active')!r}"
print(f"smoke ok: version={expected} native_active={payload.get('native_active')}")
PY
