#!/bin/sh
# Install each development build at the same path with the same signing identity.
set -eu
cd "$(dirname "$0")/.."
cargo build --release --locked
install_root="$HOME/Applications"
mkdir -p "$install_root"
stage=$(mktemp -d "$install_root/.studio-build.XXXXXX")
trap 'rm -rf "$stage"' EXIT
name="Studio Record Development.app"
bundle="$stage/$name"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources/Licenses"
/usr/bin/install -m 755 target/release/studio-record "$bundle/Contents/MacOS/studio-record"
cp packaging/macos/Info.plist "$bundle/Contents/"
cp LICENSE-* assets/fonts/*-OFL.txt "$bundle/Contents/Resources/Licenses/"
for key in CFBundleDisplayName CFBundleName; do
    /usr/libexec/PlistBuddy -c "Set :$key Studio Record Development" "$bundle/Contents/Info.plist"
done
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier org.studiorecord.desktop.development' "$bundle/Contents/Info.plist"
codesign --force --timestamp=none --sign 'Studio Record Local Development' "$bundle"
codesign --verify --strict "$bundle"
if [ -e "$install_root/$name" ]; then
    mv "$install_root/$name" "$stage/previous.app"
fi
if ! mv "$bundle" "$install_root/$name"; then
    if [ -e "$stage/previous.app" ]; then mv "$stage/previous.app" "$install_root/$name"; fi
    exit 1
fi
