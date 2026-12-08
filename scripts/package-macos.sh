#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
cargo build --locked --release --target-dir target

mkdir -p dist
app="$PWD/dist/AppFreeze.app"
work="$(mktemp -d "$PWD/dist/.package.XXXXXX")"
staged_app="$work/AppFreeze.app"
previous_app="$work/previous.app"
cleanup() {
    if [ -d "$previous_app" ] && [ ! -e "$app" ]; then
        mv "$previous_app" "$app" || return
    fi
    rm -rf "$work"
}
trap cleanup EXIT
iconset="$work/AppFreeze.iconset"
mkdir "$iconset"
for points in 16 32 128 256 512; do
    /usr/bin/sips -z "$points" "$points" icon.png \
        --out "$iconset/icon_${points}x${points}.png" >/dev/null
    pixels=$((points * 2))
    /usr/bin/sips -z "$pixels" "$pixels" icon.png \
        --out "$iconset/icon_${points}x${points}@2x.png" >/dev/null
done
/usr/bin/iconutil -c icns "$iconset" -o "$work/AppFreeze.icns"

mkdir -p "$staged_app/Contents/MacOS" "$staged_app/Contents/Resources"
install -m 644 packaging/Info.plist "$staged_app/Contents/Info.plist"
install -m 644 "$work/AppFreeze.icns" "$staged_app/Contents/Resources/AppFreeze.icns"
install -m 755 target/release/app-freeze "$staged_app/Contents/MacOS/app-freeze"
/usr/bin/codesign --force --sign - "$staged_app"
/usr/bin/codesign --verify --strict "$staged_app"

# Give Launch Services a fresh bundle when its icon or metadata changes.
if [ -e "$app" ]; then
    mv "$app" "$previous_app"
fi
mv "$staged_app" "$app"
printf '%s\n' "$app"
