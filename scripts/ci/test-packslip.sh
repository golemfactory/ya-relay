#!/usr/bin/env bash
# Exercise the exact release archive and manifest without using a release identity.
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

archives=(dist/*.tar.gz)
test "${#archives[@]}" -eq 1
tar -xzf "${archives[0]}" -C "$work" bin/ya-relay-server
test -x "$work/bin/ya-relay-server"
cmp "$work/bin/ya-relay-server" dist/ya-relay-server

curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 \
    https://github.com/jdx/packslip/releases/download/v1.12.1/packslip-v1.12.1-linux-x64 \
    -o "$work/packslip"
echo "e3a61ce3f786228f8b8918fb9ec58785ef4e6212370a57269b67e4788d6dfca5  $work/packslip" | sha256sum --check --strict
chmod +x "$work/packslip"
"$work/packslip" keygen --out "$work/test.key"
"$work/packslip" create --manifest dist/release.toml --key "$work/test.key" --no-log --out "$work"
"$work/packslip" verify "$work/packslip.sigstore.json" --pubkey "$work/test.pub" \
    --allow-unlogged --artifact "${archives[0]}"
