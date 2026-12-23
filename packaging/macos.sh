#!/bin/bash
# Builds target/dist/dataview-macos-arm64.zip with Dataview.app in it. Runs on a Mac.
set -euo pipefail
cd "$(dirname "$0")/.."
# Compiles the shaders when the app starts, so that the build needs no full Xcode.
cargo build --release --locked --features gpui_platform/runtime_shaders

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
app=target/dist/Dataview.app
icons=target/dist/logo.iconset
rm -rf "$app" "$icons"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$icons"
cp target/release/dataview "$app/Contents/MacOS/dataview"
cp LICENSE "$app/Contents/Resources/"
for size in 16 32 128 256; do
    sips -z $size $size assets/logo.png --out "$icons/icon_${size}x$size.png" > /dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/logo.icns"
rm -r "$icons"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Dataview</string>
    <key>CFBundleIdentifier</key><string>dataview</string>
    <key>CFBundleExecutable</key><string>dataview</string>
    <key>CFBundleIconFile</key><string>logo</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
# Without an Apple account this is only a local signature, which Apple silicon insists on.
codesign --force --sign - "$app"
rm -f target/dist/dataview-macos-arm64.zip
ditto -c -k --keepParent "$app" target/dist/dataview-macos-arm64.zip
