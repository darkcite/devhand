#!/bin/zsh
# Builds devhand, signs it and installs ~/Applications/devhand.app.
# A running server keeps its old binary until the client restarts it.
# The first signature may raise one keychain dialog: choose "Always Allow".
set -euo pipefail

here=${0:A:h}
root=${here:h}
identity=${DEVHAND_IDENTITY:-devhand-local}
app=~/Applications/devhand.app
id=io.github.darkcite.devhand
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)

cargo build --release --locked --manifest-path "$root/Cargo.toml"
"$here/make-cert.sh" "$identity"

mkdir -p ~/Applications
stage=$(mktemp -d ~/Applications/.devhand-XXXXXX)
trap 'rm -rf "$stage"' EXIT
new=$stage/devhand.app
mkdir -p "$new/Contents/MacOS"
cp "${CARGO_TARGET_DIR:-$root/target}/release/devhand" "$new/Contents/MacOS/devhand"
cat > "$new/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>$id</string>
  <key>CFBundleName</key><string>devhand</string>
  <key>CFBundleExecutable</key><string>devhand</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSUIElement</key><true/>
  <key>NSDocumentsFolderUsageDescription</key><string>Commands you or your assistant run need your project files.</string>
  <key>NSDesktopFolderUsageDescription</key><string>Commands you or your assistant run need your files.</string>
  <key>NSDownloadsFolderUsageDescription</key><string>Commands you or your assistant run need your files.</string>
</dict></plist>
PLIST

codesign --force --sign "$identity" --identifier "$id" --timestamp=none "$new"
codesign --verify --strict "$new"
"$new/Contents/MacOS/devhand" version

if [[ -e $app ]]; then mv "$app" "$stage/old.app"; fi
mv "$new" "$app"
echo "installed $app"
codesign -d -r- "$app" 2>&1 | grep designated
