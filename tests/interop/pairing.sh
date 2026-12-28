#!/usr/bin/env bash
# The SHIP Pairing Service against `ship-go`, in both roles.
#
# Each direction gets a Docker network of its own, which carries multicast between its two
# containers: they find each other by mDNS, and nobody is told an address or an SKI. The
# device prints its QR code, the control unit is given that code, and both ends have to
# report the connection.
#
#   tests/interop/pairing.sh        needs Docker, on Linux or macOS
set -euo pipefail
cd "$(dirname "$0")/../.."

run="eebus-pairing-$$"
ours=rust:1-slim-bookworm
theirs=eebus-interop-pairing
target="${PAIRING_TARGET_DIR:-$PWD/target/pairing-interop}"
mkdir -p "$target/registry"

cleanup() {
    docker rm -f "$run"-{1,2}-{device,unit} >/dev/null 2>&1 || true
    docker network rm "$run-1" "$run-2" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker build -q -t "$theirs" -f tests/interop/pairing.Dockerfile tests/interop >/dev/null &
docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/src:ro" -v "$target:/target" -w /src \
    -e CARGO_HOME=/target/registry -e CARGO_TARGET_DIR=/target "$ours" \
    cargo build --quiet --locked --features full --example steuerbox --example heat_pump
wait $!

# start NAME NETWORK IMAGE COMMAND…
start() {
    local name=$1 network=$2 image=$3
    shift 3
    docker run -d --name "$name" --network "$network" -w /tmp \
        -v "$target/debug/examples:/eebus:ro" "$image" "$@" >/dev/null
}

# expect NAME PATTERN: the first match in a container's log, or its log and a failure.
expect() {
    local match
    for _ in $(seq 180); do
        match=$(docker logs "$1" 2>&1 | grep -o -m1 -- "$2" || true)
        if [ -n "$match" ]; then
            printf '%s\n' "$match"
            return
        fi
        sleep 0.25
    done
    { echo "FAIL: $1 never logged: $2"; docker logs "$1" 2>&1 | tail -40; } >&2
    return 1
}

docker network create "$run-1" >/dev/null
docker network create "$run-2" >/dev/null

echo "ship-go's device trusts this crate's control box"
start "$run-1-device" "$run-1" "$theirs" listener --secret 1234567890abcdef1234567890abcdef
code=$(expect "$run-1-device" 'SHIP;.*ENDSHIP;')
start "$run-1-unit" "$run-1" "$ours" /eebus/steuerbox --pair-with "$code"

echo "this crate's heat pump trusts ship-go's control unit"
start "$run-2-device" "$run-2" "$ours" /eebus/heat_pump --pairing
code=$(expect "$run-2-device" 'SHIP;.*ENDSHIP;')
start "$run-2-unit" "$run-2" "$theirs" announcer "$code"

expect "$run-1-device" 'Device connected and ready'
expect "$run-1-unit" 'connected to .*'
expect "$run-2-device" 'paired itself with a valid shippairing request'
expect "$run-2-device" 'completed the handshake'
expect "$run-2-unit" 'Device connected and ready'
echo "ok"
