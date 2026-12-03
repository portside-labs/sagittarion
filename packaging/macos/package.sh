#!/usr/bin/env bash
# Bundles a release build into Sagittarion.app, then a .dmg and a .zip of it:
#
#   packaging/macos/package.sh <target triple> <version> <arch label> <output folder>
#   e.g. packaging/macos/package.sh aarch64-apple-darwin 1.0.0 arm64 dist
#
# Expects target/<target triple>/release/sagittarion to be built. Signs with the identity in
# $MACOS_SIGN_IDENTITY (a "Developer ID Application" certificate in the keychain) when it is set, with
# the hardened runtime, and ad hoc otherwise. Notarizes and staples when $APPLE_API_KEY (the path of an
# App Store Connect API key, .p8), $APPLE_API_KEY_ID and $APPLE_API_ISSUER are set too.
set -euo pipefail

target=$1
version=$2
arch=$3
out=$4

root=$(cd "$(dirname "$0")/../.." && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

app="$work/Sagittarion.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$root/target/$target/release/sagittarion" "$app/Contents/MacOS/Sagittarion"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

iconset="$work/Sagittarion.iconset"
mkdir -p "$iconset"
for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$root/app/assets/icon.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) "$root/app/assets/icon.png" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/Sagittarion.icns"

identity=${MACOS_SIGN_IDENTITY:-}
if [ -n "$identity" ]; then
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
else
  codesign --force --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"

name="Sagittarion-$version-$arch"
stage="$work/dmg"
mkdir -p "$stage"
cp -R "$app" "$stage/"
ln -s /Applications "$stage/Applications"
# hdiutil's own estimate of the size -srcfolder needs is sometimes too small ("No space left on
# device"), so size the image from the contents with room for the file system.
size=$(( $(du -sm "$stage" | cut -f1) * 12 / 10 + 16 ))
hdiutil create -volname "Sagittarion $version" -srcfolder "$stage" -fs HFS+ -size "${size}m" -ov -format UDZO \
  "$out/$name.dmg" >/dev/null
if [ -n "$identity" ]; then
  codesign --force --timestamp --sign "$identity" "$out/$name.dmg"
fi

if [ -n "$identity" ] && [ -n "${APPLE_API_KEY:-}" ]; then
  xcrun notarytool submit "$out/$name.dmg" --key "$APPLE_API_KEY" --key-id "$APPLE_API_KEY_ID" \
    --issuer "$APPLE_API_ISSUER" --wait
  xcrun stapler staple "$out/$name.dmg"
  # The ticket covers the app inside the disk image too; staple it to the copy that goes in the zip.
  xcrun stapler staple "$app"
  spctl --assess --type execute --verbose=2 "$app"
fi

# Without the extended attributes, so the archive has no ._ files beside the app.
ditto -c -k --norsrc --noextattr --noacl --keepParent "$app" "$out/$name.zip"
echo "Built $out/$name.dmg and $out/$name.zip"
