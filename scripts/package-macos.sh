#!/bin/bash
# Builds "RustDisplay.app", a DMG and a PKG into dist/.
#
# With no configuration it produces ad-hoc signed artifacts that run on this Mac. To ship to
# other people, supply a Developer ID (see the environment variables below); the same script
# then signs with the hardened runtime and can notarize and staple.
#
#   SIGN_IDENTITY       codesign identity, default "-" (ad-hoc), e.g. "Developer ID Application: Name (TEAMID)"
#   INSTALLER_IDENTITY  productsign identity for the pkg, e.g. "Developer ID Installer: Name (TEAMID)"
#   NOTARY_PROFILE      `xcrun notarytool store-credentials` profile name; enables notarize + staple
#   BUNDLE_ID           reverse-DNS id, default local.rustdisplay.app. Screen Recording
#                       permission is tied to this id plus the signing identity.
#   MIN_MACOS           minimum macOS version written to Info.plist, default 13.0
set -euo pipefail
cd "$(dirname "$0")/.."

APP_NAME="RustDisplay"
BUNDLE_ID="${BUNDLE_ID:-local.rustdisplay.app}"
MIN_OS="${MIN_MACOS:-13.0}"
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
INSTALLER_IDENTITY="${INSTALLER_IDENTITY:-}"
NOTARY_PROFILE="${NOTARY_PROFILE:-}"
VERSION="$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)"
export MACOSX_DEPLOYMENT_TARGET="$MIN_OS"
# Keep extended attributes out of the archives as AppleDouble ("._*") files.
export COPYFILE_DISABLE=1
# Keep developer home paths out of panic locations in distributed binaries.
if [ -z "${RUSTFLAGS:-}" ] && [ -z "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=/build"
fi

DIST="dist"
APP="$DIST/$APP_NAME.app"
# Check the icon renderer before replacing previous distribution artifacts.
if ! command -v rsvg-convert >/dev/null 2>&1; then
  echo "error: rsvg-convert is required for packaging; see docs/usage.md." >&2
  exit 1
fi
rm -rf "$DIST"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
./scripts/build-macos-icon.sh "$APP/Contents/Resources/RustDisplay.icns"

# --- build: arm64 always, plus x86_64 when that Rust target is installed --------------------
targets=(aarch64-apple-darwin)
if rustup target list --installed 2>/dev/null | grep -q '^x86_64-apple-darwin$'; then
  targets+=(x86_64-apple-darwin)
else
  echo "note: x86_64-apple-darwin target not installed; building arm64 only." >&2
  echo "      for a universal app run: rustup target add x86_64-apple-darwin" >&2
fi
for t in "${targets[@]}"; do
  cargo build --release --locked -p dockcap-menubar -p dockcap-gui -p dockcap-cli --target "$t"
done

place() { # place <bin-name> <dest>
  local name="$1" dest="$2" inputs=()
  for t in "${targets[@]}"; do inputs+=("target/$t/release/$name"); done
  if [ "${#inputs[@]}" -gt 1 ]; then lipo -create "${inputs[@]}" -output "$dest"; else cp "${inputs[0]}" "$dest"; fi
  chmod 755 "$dest"
}
place dockcap-menubar "$APP/Contents/MacOS/RustDisplay"
place dockcap-gui "$APP/Contents/MacOS/RustDisplay-GUI"
place dockcap "$APP/Contents/MacOS/RustDisplay-USB"

# Keep existing scripts that address the Cargo binary names working.
ln -s RustDisplay "$APP/Contents/MacOS/dockcap-menubar"
ln -s RustDisplay-USB "$APP/Contents/MacOS/dockcap"
ln -s RustDisplay-GUI "$APP/Contents/MacOS/dockcap-gui"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$APP_NAME</string>
  <key>CFBundleDisplayName</key><string>$APP_NAME</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleExecutable</key><string>RustDisplay</string>
  <key>CFBundleIconFile</key><string>RustDisplay.icns</string>
  <key>LSUIElement</key><true/>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>$MIN_OS</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# --- sign: innermost first; hardened runtime and a timestamp only for a real identity --------
sign_args=(--force --sign "$SIGN_IDENTITY")
if [ "$SIGN_IDENTITY" != "-" ]; then sign_args+=(--options runtime --timestamp); fi
codesign "${sign_args[@]}" "$APP/Contents/MacOS/RustDisplay-USB"
codesign "${sign_args[@]}" "$APP/Contents/MacOS/RustDisplay-GUI"
codesign "${sign_args[@]}" "$APP/Contents/MacOS/RustDisplay"
codesign "${sign_args[@]}" "$APP"
# macOS can stamp com.apple.provenance on every file a tracked process writes, and on some
# systems it cannot be removed. Clear what can be cleared; what remains is harmless: the
# signature does not cover it, and package extraction restores it as an ordinary attribute
# (no "._*" files end up in the installed app). The signature is re-verified below.
xattr -cr "$APP" || true
codesign --verify --deep --strict --verbose=2 "$APP"

# --- DMG (drag to Applications) --------------------------------------------------------------
DMG="$DIST/RustDisplay-$VERSION.dmg"
mkdir -p "$DIST/dmgroot"
cp -R "$APP" "$DIST/dmgroot/"
xattr -cr "$DIST/dmgroot" || true
ln -s /Applications "$DIST/dmgroot/Applications"
hdiutil create -quiet -volname "$APP_NAME" -srcfolder "$DIST/dmgroot" -ov -format UDZO "$DMG"
[ "$SIGN_IDENTITY" = "-" ] || codesign --force --sign "$SIGN_IDENTITY" --timestamp "$DMG"

# Use a fixed app path within the selected domain. Searching by bundle ID can
# accidentally upgrade a build directory or a mounted disk image.
rm "$DIST/dmgroot/Applications"
COMPONENT="$DIST/RustDisplay-component.pkg"
PKG="$DIST/RustDisplay-$VERSION.pkg"
pkgbuild --quiet --root "$DIST/dmgroot" --install-location /Applications \
  --component-plist scripts/macos-component.plist \
  --identifier "$BUNDLE_ID.pkg" --version "$VERSION" "$COMPONENT"

# Keep system installs system-wide. Otherwise install as the current user,
# including upgrades from a drag-installed ~/Applications/RustDisplay.app.
cat > "$DIST/Distribution" <<XML
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
  <title>RustDisplay $VERSION</title>
  <options customize="never" require-scripts="false" hostArchitectures="x86_64,arm64"/>
  <domains enable_anywhere="false"
           enable_currentUserHome="!system.files.fileExistsAtPath('/Applications/RustDisplay.app')"
           enable_localSystem="system.files.fileExistsAtPath('/Applications/RustDisplay.app')"/>
  <choices-outline><line choice="app"/></choices-outline>
  <choice id="app" visible="false"><pkg-ref id="$BUNDLE_ID.pkg"/></choice>
  <pkg-ref id="$BUNDLE_ID.pkg" version="$VERSION">RustDisplay-component.pkg</pkg-ref>
  <pkg-ref id="$BUNDLE_ID.pkg"><must-close><app id="$BUNDLE_ID"/></must-close></pkg-ref>
</installer-gui-script>
XML
product_args=(--distribution "$DIST/Distribution" --package-path "$DIST")
if [ -n "$INSTALLER_IDENTITY" ]; then
  product_args+=(--sign "$INSTALLER_IDENTITY" --timestamp)
fi
productbuild --quiet "${product_args[@]}" "$PKG"
rm -f "$COMPONENT" "$DIST/Distribution"

# --- notarize + staple (Developer ID only) ---------------------------------------------------
if [ -n "$NOTARY_PROFILE" ] && [ "$SIGN_IDENTITY" != "-" ]; then
  for f in "$DMG" "$PKG"; do
    xcrun notarytool submit "$f" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$f"
  done
elif [ -n "$NOTARY_PROFILE" ]; then
  echo "warning: NOTARY_PROFILE ignored because SIGN_IDENTITY is ad-hoc" >&2
fi

rm -rf "$DIST/dmgroot"
echo
echo "built $APP_NAME $VERSION ($(IFS=,; echo "${targets[*]}")), signing identity: $SIGN_IDENTITY"
( cd "$DIST" && shasum -a 256 "RustDisplay-$VERSION.dmg" "RustDisplay-$VERSION.pkg" | tee SHA256SUMS )
