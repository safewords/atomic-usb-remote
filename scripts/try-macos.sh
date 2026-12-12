#!/usr/bin/env bash
# Plugs the simulated printer into this Mac, with no cluster: a local gateway in front of the
# simulated device, and the agent attaching it. Needs a development Mac (docs/macos.md).
# SUDO=sudo runs the agent as root, as the service does. Ctrl-C unplugs it.
set -euo pipefail
cd "$(dirname "$0")/.."
agent=$(scripts/sign-macos-dev.sh)
cargo build --quiet --release -p atomic-usb-remote-gateway --example fake_gateway
work=$(mktemp -d)
token=$(openssl rand -hex 16)
printf 'computers:\n  - name: this-mac\n    tokenSha256: %s\n    devices: ["usb-sim-*"]\n' \
	"$(printf %s "$token" | shasum -a 256 | cut -d' ' -f1)" > "$work/computers.yaml"
target/release/examples/fake_gateway 127.0.0.1:18080 "$work/computers.yaml" 2> "$work/gateway.log" &
gateway=$!
trap 'kill $gateway 2>/dev/null; echo "gateway log:"; cat "$work/gateway.log"; rm -rf "$work"' EXIT
sleep 1
config="$work/config.toml"
echo "$token" | "$agent" --config "$config" login --gateway http://127.0.0.1:18080
"$agent" --config "$config" attach usb-sim-printer
echo "Running the agent; in another terminal: system_profiler SPUSBDataType | grep -A8 'Simulated Printer'"
${SUDO:-} env RUST_LOG="${RUST_LOG:-info,atomic_usb_remote::host::macos=debug}" "$agent" --config "$config" run
