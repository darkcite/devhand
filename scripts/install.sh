#!/bin/zsh
# Builds devhand, signs it and installs ~/Applications/devhand.app.
# Run it again to update. A running server keeps its old binary until your MCP
# client restarts it.
set -euo pipefail

here=${0:A:h}
root=${here:h}
identity=${DEVHAND_IDENTITY:-devhand-local}
app=~/Applications/devhand.app
id=io.github.darkcite.devhand

if [[ $(uname) != Darwin ]]; then
  echo "devhand runs on macOS only." >&2
  exit 1
fi
if ! command -v cargo >/dev/null; then
  echo "Rust is missing. Install it from https://rustup.rs and run this again." >&2
  exit 1
fi
if ! xcode-select -p >/dev/null 2>&1; then
  echo "The Xcode command line tools are missing. Run: xcode-select --install" >&2
  exit 1
fi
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

# The first signature may raise a keychain dialog: choose "Always Allow".
codesign --force --sign "$identity" --identifier "$id" --timestamp=none "$new" 2>/dev/null
codesign --verify --strict "$new"
"$new/Contents/MacOS/devhand" version >/dev/null

if [[ -e $app ]]; then mv "$app" "$stage/old.app"; fi
mv "$new" "$app"

bin=$app/Contents/MacOS/devhand
cat <<DONE

Installed devhand $version in $app

Next, tell your MCP client about it, then restart the client.

Claude Desktop: add this to "mcpServers" in
~/Library/Application Support/Claude/claude_desktop_config.json

    "devhand": { "command": "$bin", "args": ["serve"] }

Claude Code:

    claude mcp add --scope user devhand -- "$bin" serve

Optional: scripts/install-menubar.sh adds a status icon next to the clock.
DONE
