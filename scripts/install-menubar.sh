#!/bin/zsh
# Builds, signs, installs and starts the menu bar status app:
# ~/Applications/devhand-menu.app. Run scripts/install.sh first.
set -euo pipefail

here=${0:A:h}
root=${here:h}
identity=${DEVHAND_IDENTITY:-devhand-local}
app=~/Applications/devhand-menu.app
id=io.github.darkcite.devhand.menu
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)

if [[ ! -x ~/Applications/devhand.app/Contents/MacOS/devhand ]]; then
  echo "Run scripts/install.sh first: the menu bar app shows what devhand reports." >&2
  exit 1
fi
if ! xcrun --find swiftc >/dev/null 2>&1; then
  echo "The Swift compiler is missing. Run: xcode-select --install" >&2
  exit 1
fi

"$here/make-cert.sh" "$identity"
mkdir -p ~/Applications
stage=$(mktemp -d ~/Applications/.devhand-XXXXXX)
trap 'rm -rf "$stage"' EXIT
new=$stage/devhand-menu.app
mkdir -p "$new/Contents/MacOS"

xcrun swiftc -O -swift-version 5 -parse-as-library -target "$(uname -m)-apple-macos14" \
  "$root/menubar/DevhandMenu.swift" -o "$new/Contents/MacOS/devhand-menu"

cat > "$new/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>$id</string>
  <key>CFBundleName</key><string>devhand</string>
  <key>CFBundleExecutable</key><string>devhand-menu</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>
PLIST

codesign --force --sign "$identity" --identifier "$id" --timestamp=none "$new" 2>/dev/null
codesign --verify --strict "$new"

pkill -x devhand-menu || true
if [[ -e $app ]]; then mv "$app" "$stage/old.app"; fi
mv "$new" "$app"
open "$app"
echo "Installed and started $app
Look for the terminal icon next to the clock."
