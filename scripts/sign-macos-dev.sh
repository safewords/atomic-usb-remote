#!/usr/bin/env bash
# Builds the agent and signs it ad hoc with the USB host controller entitlement, for a development
# Mac whose entitlement checks are relaxed (docs/macos.md). On any other Mac macOS kills the
# result at launch. Prints the path of the signed binary.
set -euo pipefail
cd "$(dirname "$0")/.."
profile="${PROFILE:-release}"
cargo build --quiet --profile "$profile" -p atomic-usb-remote
dir=target/$([ "$profile" = dev ] && echo debug || echo "$profile")
codesign --force --sign - --entitlements client/macos/entitlements.plist "$dir/atomic-usb-remote"
codesign -d --entitlements - --xml "$dir/atomic-usb-remote" 2>/dev/null | grep -q host-controller-interface
echo "$PWD/$dir/atomic-usb-remote"
