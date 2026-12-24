#!/bin/bash
# Makes target/release/rmstsc.app from the release build. Signed with $RMSTSC_SIGN_IDENTITY, or else
# the "Developer ID Application" certificate in the keychain: macOS then knows the next build as the
# same program and keeps its permissions. Without one it is signed ad hoc, and macOS asks for the
# keychain and Accessibility permissions again after each new build.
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
identity=${RMSTSC_SIGN_IDENTITY:-$(security find-identity -v -p codesigning | awk '/"Developer ID Application: / { print $2; exit }')}
[ -n "$identity" ] || echo "no Developer ID Application certificate: signing ad hoc"
codesign --force --sign "${identity:--}" "$app"
echo "made $app"
