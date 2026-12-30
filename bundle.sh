#!/usr/bin/env bash
# Builds "FIP.app" from the release binary.
#
# Usage: ./bundle.sh [-ytmusic]
#   -ytmusic   the likes are also sent to a fip-server, which adds them to a Radio
#              France account and a YouTube Music playlist. Adds the address and
#              the token of the server to the Settings window.
#
# Set UNIVERSAL=1 to also build for Intel (requires the x86_64 target:
# `rustup target add x86_64-apple-darwin`) and merge both with lipo.
set -euo pipefail

FEATURES=""
for arg in "$@"; do
  case "$arg" in
    -ytmusic | --ytmusic) FEATURES="ytmusic" ;;
    *)
      echo "✗ unknown option: $arg" >&2
      echo "  Usage: $0 [-ytmusic]" >&2
      exit 2
      ;;
  esac
done

cd "$(dirname "$0")"

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

if ! command -v cargo >/dev/null 2>&1; then
  echo "✗ cargo not found. Install Rust (https://rustup.rs) and run this script again." >&2
  exit 1
fi

APP="FIP.app"
BIN="fip-menubar-light"

if [ "${UNIVERSAL:-0}" = "1" ]; then
  echo "▸ cargo build --release (arm64 + x86_64)${FEATURES:+, with $FEATURES}"
  cargo build --release --features "$FEATURES" --target aarch64-apple-darwin
  cargo build --release --features "$FEATURES" --target x86_64-apple-darwin
  mkdir -p target/universal
  lipo -create -output "target/universal/$BIN" \
    "target/aarch64-apple-darwin/release/$BIN" \
    "target/x86_64-apple-darwin/release/$BIN"
  BUILT="target/universal/$BIN"
else
  echo "▸ cargo build --release${FEATURES:+, with $FEATURES}"
  cargo build --release --features "$FEATURES"
  BUILT="target/release/$BIN"
fi

echo "▸ assembling $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp Info.plist "$APP/Contents/Info.plist"
if [ "$FEATURES" = "ytmusic" ]; then
  # Shown when macOS (15+) asks for access to the local network.
  plutil -insert NSLocalNetworkUsageDescription \
    -string "FIP sends your likes to the server entered in its settings." \
    "$APP/Contents/Info.plist"
fi
cp FIP.icns "$APP/Contents/Resources/FIP.icns"
cp "$BUILT" "$APP/Contents/MacOS/$BIN"
chmod +x "$APP/Contents/MacOS/$BIN"

# Ad-hoc re-signing: copying the binary and injecting the Info.plist invalidates the
# ad-hoc signature applied by the linker. We re-sign the complete bundle (free,
# no developer account required). This does NOT notarize: on another Mac, the
# recipient will have to remove the quarantine (see message below).
echo "▸ ad-hoc signing the bundle"
codesign --force --sign - "$APP"
codesign --verify --strict "$APP" && echo "✓ ad-hoc signature valid"

echo "✓ $APP ready."
echo "  Run:      open '$APP'"
echo "  Install:  cp -r '$APP' /Applications/"
echo
echo "  On ANOTHER Mac (app not notarized), clear the quarantine flag once:"
echo "    xattr -dr com.apple.quarantine '/Applications/$APP'"
