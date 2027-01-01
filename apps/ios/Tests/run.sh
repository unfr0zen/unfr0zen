#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export PATH="$PATH:$PWD/../../.work/go/bin"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
(cd WireGuard && go test ./... && go build -buildmode=c-archive -o "$tmp/tunnel.a" .)
for test in Routing Connection Temperature; do
    swiftc -import-objc-header WireGuard/Tunnel.h Thermostat/Connection.swift Thermostat/Routing.swift \
        Thermostat/Model.swift "Tests/${test}Tests.swift" "$tmp/tunnel.a" -framework Security \
        -framework CoreFoundation -lresolv -o "$tmp/$test"
    "$tmp/$test"
done
