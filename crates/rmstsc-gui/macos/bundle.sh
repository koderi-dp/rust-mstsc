#!/bin/bash
# Makes target/release/rmstsc.app from the release build. Signed for this machine only (ad hoc):
# macOS asks for the keychain and Accessibility permissions again after each new build.
set -euo pipefail
cd "$(dirname "$0")/../../.."
cargo build --release -p rmstsc-gui
gui=crates/rmstsc-gui
app=target/release/rmstsc.app
version=$(sed -n 's/^version = "\(.*\)"/\1/p' $gui/Cargo.toml | head -1)
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/" $gui/macos/Info.plist > "$app/Contents/Info.plist"
cp $gui/assets/icon.icns "$app/Contents/Resources/icon.icns"
cp target/release/rmstsc-gui "$app/Contents/MacOS/rmstsc-gui"
codesign --force --sign - "$app"
echo "made $app"
