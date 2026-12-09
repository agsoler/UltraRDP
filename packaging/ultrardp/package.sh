#!/bin/bash
# Assemble a release in a new directory after building the Rust and HID binaries.
set -euo pipefail
umask 022
cd "$(dirname "$0")/../.."
target=${CARGO_TARGET_DIR:-target}
out="$target/UltraRDP-0.3.5-arm64"
src=packaging/ultrardp
app="$out/UltraRDP.app"
bin="$app/Contents/MacOS/UltraRDP"
[[ $(uname -m) == arm64 ]] || { echo 'Build on Apple silicon.' >&2; exit 1; }
mkdir "$out"
mkdir -p "$app/Contents/MacOS" "$out/licenses"
install -m 644 "$src/Info.plist" "$app/Contents/"
install -m 755 "$target/release/macrdp" "$bin"
install -m 755 packaging/macrdp-vhid/build/macrdp-vhid "$out/macrdp-vhid"
# Local developer toolchain directories must not be runtime search paths.
strip -S -x "$bin" "$out/macrdp-vhid"
paths=$(otool -l "$bin" | awk '/cmd LC_RPATH/{getline;getline;sub(/^ *path /,"");sub(/ \(offset [0-9]+\)$/,"");print}')
while IFS= read -r path; do
    [[ -z $path || $path == /usr/lib/swift ]] && continue
    install_name_tool -delete_rpath "$path" "$bin"
done <<< "$paths"
codesign --force --sign - --timestamp=none --identifier local.ultrardp.helper "$out/macrdp-vhid"
codesign --force --sign - --timestamp=none "$app"
install -m 755 "$src"/{install,uninstall,upgrade,configure,launch-ultrardp}.sh "$out/"
install -m 644 "$src"/licenses/*.txt LICENSE-MIT LICENSE-APACHE "$out/licenses/"
install -m 644 README.md "$src"/{DEPLOY.md,UltraRDP.rdp} "$out/"
find "$out" -type d -exec chmod 755 {} +
"$out/install.sh" --check
"$out/upgrade.sh" --check
"$bin" --version
(cd "$target" && /usr/bin/zip -qrX UltraRDP-0.3.5-arm64.zip UltraRDP-0.3.5-arm64)
echo "Release archive in $target"
