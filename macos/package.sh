#!/bin/sh
# Build the arm64 or x86_64 app for the current Mac, with microphone privacy metadata.
set -eu
cd "$(dirname "$0")/.."
cargo build --locked --release
version=$(./target/release/jetkvm-remote --version | cut -d' ' -f2)
app="target/release/JetKVM Remote.app"
contents="$app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
sed "s/APP_VERSION/$version/g" macos/Info.plist > "$contents/Info.plist"
plutil -lint "$contents/Info.plist"
install -m 755 target/release/jetkvm-remote "$contents/MacOS/jetkvm-remote.new"
mv "$contents/MacOS/jetkvm-remote.new" "$contents/MacOS/jetkvm-remote"
install -m 755 macos/launch.sh "$contents/MacOS/JetKVM Remote"
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
"$contents/MacOS/JetKVM Remote" --version
