#!/usr/bin/env bash
set -euo pipefail

# AppKit selects native window controls from the linked SDK. During packaging
# check the selected toolchain; release verification passes the Mach-O SDK.
if [[ $# -eq 0 ]]; then
  sdk="$(xcrun --sdk "${SDKROOT:-macosx}" --show-sdk-version)"
else
  sdk="$1"
fi
if [[ "$sdk" =~ ^([1-9][0-9]*)\.[0-9]+(\.[0-9]+)?$ ]] && (( BASH_REMATCH[1] >= 26 )); then
  printf '%s\n' "$sdk"
else
  echo "Expected macOS SDK 26+ for native window controls, found '$sdk'. Select a recent Xcode or Command Line Tools and rebuild." >&2
  exit 1
fi
