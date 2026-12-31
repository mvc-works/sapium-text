#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="Sapium Text"
BIN_NAME="sapium-text"
BUNDLE_ID="org.mvcworks.sapium-text"
VERSION="$(awk -F '"' '/^version =/{print $2; exit}' "$ROOT_DIR/Cargo.toml")"
MIN_MACOS="${MACOSX_DEPLOYMENT_TARGET:-14.0}"

DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/$APP_NAME.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
ICON_SRC="$ROOT_DIR/assets/icon-1024.png"

echo "==> Building release binary (MACOSX_DEPLOYMENT_TARGET=$MIN_MACOS)..."
cd "$ROOT_DIR"
MACOSX_DEPLOYMENT_TARGET="$MIN_MACOS" cargo build --release

echo "==> Generating AppIcon.icns from $ICON_SRC..."
ICONSET_DIR="$DIST_DIR/AppIcon.iconset"
rm -rf "$ICONSET_DIR" "$APP_DIR"
mkdir -p "$ICONSET_DIR" "$MACOS_DIR" "$RESOURCES_DIR"

# Generate standard macOS iconset sizes
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$ICON_SRC" --out "$ICONSET_DIR/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" "$ICON_SRC" --out "$ICONSET_DIR/icon_${size}x${size}@2x.png" >/dev/null
done

iconutil -c icns "$ICONSET_DIR" -o "$RESOURCES_DIR/AppIcon.icns"
rm -rf "$ICONSET_DIR"

echo "==> Assembling $APP_DIR..."
cp "$ROOT_DIR/target/release/$BIN_NAME" "$MACOS_DIR/$BIN_NAME"
chmod +x "$MACOS_DIR/$BIN_NAME"

if [ -f "$ROOT_DIR/helpers/sapium-dictate.swift" ] && command -v swiftc >/dev/null 2>&1; then
  echo "==> Building sapium-dictate speech helper..."
  ARCH="$(uname -m)"
  swiftc -O -target "${ARCH}-apple-macosx${MIN_MACOS}" \
    "$ROOT_DIR/helpers/sapium-dictate.swift" \
    -o "$MACOS_DIR/sapium-dictate"
  chmod +x "$MACOS_DIR/sapium-dictate"
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleExecutable</key>
    <string>${BIN_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MIN_MACOS}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>Sapium Text uses the microphone for voice dictation in the Tasks composer.</string>
    <key>NSSpeechRecognitionUsageDescription</key>
    <string>Sapium Text uses macOS Speech Recognition to transcribe your voice into text.</string>
    <key>CFBundleDocumentTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Markdown Document</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeExtensions</key>
            <array>
                <string>md</string>
                <string>markdown</string>
                <string>mdx</string>
            </array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Plain Text &amp; Cirru Document</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeExtensions</key>
            <array>
                <string>txt</string>
                <string>cirru</string>
                <string>json</string>
                <string>toml</string>
                <string>yaml</string>
                <string>yml</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing app bundle..."
codesign --force --deep --sign - "$APP_DIR"

echo ""
echo "Done! Packaged: $APP_DIR"
echo "Binary size: $(du -sh "$MACOS_DIR/$BIN_NAME" | awk '{print $1}')"
echo "Bundle size: $(du -sh "$APP_DIR" | awk '{print $1}')"
echo ""
echo "Optional install to /Applications & CLI symlink:"
echo "  rm -rf \"/Applications/$APP_NAME.app\" && cp -R \"$APP_DIR\" \"/Applications/\""
echo "  ln -sf \"/Applications/$APP_NAME.app/Contents/MacOS/$BIN_NAME\" /usr/local/bin/sapium"
