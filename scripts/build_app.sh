#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_PATH="/Applications/SpotApple.app"

export PATH="$HOME/.cargo/bin:$PATH"
cd "$ROOT"

cargo test
cargo build --release

rm -rf "$APP_PATH"
mkdir -p "$APP_PATH/Contents/MacOS" "$APP_PATH/Contents/Resources"
cp "$ROOT/target/release/spotapple" "$APP_PATH/Contents/MacOS/spotapple"
cp "$ROOT/bundle/Info.plist" "$APP_PATH/Contents/Info.plist"
if [ -f "$ROOT/assets/AppIcon.icns" ]; then
  cp "$ROOT/assets/AppIcon.icns" "$APP_PATH/Contents/Resources/AppIcon.icns"
fi

codesign --force --deep -s - "$APP_PATH"
codesign --verify --deep --strict "$APP_PATH"
echo "Built and installed: $APP_PATH"
