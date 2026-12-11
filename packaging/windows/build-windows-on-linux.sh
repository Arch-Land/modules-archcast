#!/usr/bin/env bash
# Build the Windows MSI + portable exe on Linux (Arch), without Windows.
#   sudo pacman -S --needed rustup mingw-w64-gcc msitools curl unzip zip
#   rustup target add x86_64-pc-windows-gnu
#   ./packaging/windows/build-windows-on-linux.sh       -> dist-local/
# Same contents as the CI build (archcast + bundled ffmpeg), with two differences:
#   - the MSI has no firewall exception (wixl can't add one): Windows may ask once
#   - built with MinGW instead of MSVC
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
FFMPEG_URL=${FFMPEG_URL:-https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-12-03-12-48/ffmpeg-N-129473-g979c397ce7-win64-gpl-shared.zip}
FFMPEG_SHA256=${FFMPEG_SHA256:-3c665c2032a2b5820c628fbb40472df695a12b0c769b7f289f6f45a58e46e84a}
TARGET=x86_64-pc-windows-gnu
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
WORK="$ROOT/target/windows-on-linux"
OUT="$ROOT/dist-local"

for t in cargo rustup x86_64-w64-mingw32-gcc wixl curl unzip zip; do
  command -v "$t" >/dev/null || {
    echo "missing: $t"
    echo "  sudo pacman -S --needed rustup mingw-w64-gcc msitools curl unzip zip"
    echo "  rustup target add $TARGET"
    exit 1; }
done
rustup target list --installed | grep -qx "$TARGET" || { echo "run: rustup target add $TARGET"; exit 1; }

echo "== ffmpeg for Windows"
mkdir -p "$WORK"
if [ ! -f "$WORK/ffmpeg.zip" ]; then
  curl -fL --proto '=https' -o "$WORK/ffmpeg.zip.part" "$FFMPEG_URL"
  mv "$WORK/ffmpeg.zip.part" "$WORK/ffmpeg.zip"
fi
printf '%s  %s\n' "$FFMPEG_SHA256" "$WORK/ffmpeg.zip" | sha256sum --check --status || {
  echo "ffmpeg ZIP SHA-256 verification failed"
  exit 1
}
rm -rf "$WORK/raw" "$WORK/ffbundle" "$WORK/ffbundle.zip"
unzip -q "$WORK/ffmpeg.zip" -d "$WORK/raw"
BIN=$(find "$WORK/raw" -type d -name bin | head -1)
mkdir -p "$WORK/ffbundle"
cp "$BIN/ffmpeg.exe" "$BIN/ffplay.exe" "$BIN"/*.dll "$WORK/ffbundle/"
cp "$(find "$WORK/raw" -name LICENSE.txt | head -1)" "$WORK/ffbundle/FFMPEG-LICENSE.txt"
# the build must support SRT (encrypted transport) and gdigrab (screen capture)
grep -qa "libsrt" "$WORK"/ffbundle/avformat-*.dll || { echo "ffmpeg build lacks SRT"; exit 1; }
grep -qa "gdigrab" "$WORK"/ffbundle/avdevice-*.dll || { echo "ffmpeg build lacks gdigrab"; exit 1; }
(cd "$WORK/ffbundle" && zip -q -9 ../ffbundle.zip ./*)

echo "== archcast.exe for the MSI (ffmpeg installed next to it)"
cargo build --release --locked --target "$TARGET"
mkdir -p "$OUT"
cp "target/$TARGET/release/archcast.exe" "$WORK/archcast.exe"

echo "== portable exe (ffmpeg embedded)"
ARCHCAST_FFMPEG_ZIP="$WORK/ffbundle.zip" cargo build --release --locked --features bundle-ffmpeg --target "$TARGET"
cp "target/$TARGET/release/archcast.exe" "$OUT/archcast-$VERSION-portable.exe"

echo "== MSI"
# ffmpeg files go straight into INSTALLFOLDER next to archcast.exe (one component per file)
{
  echo '<?xml version="1.0" encoding="utf-8"?>'
  echo '<Wix xmlns="http://schemas.microsoft.com/wix/2006/wi"><Fragment>'
  echo '<DirectoryRef Id="INSTALLFOLDER">'
  i=0
  for f in $(cd "$WORK/ffbundle" && ls | sort); do
    i=$((i+1))
    echo "<Component Id=\"ff$i\" Guid=\"*\" Win64=\"yes\"><File Id=\"ff$i\" KeyPath=\"yes\" Source=\"\$(var.FfmpegDir)/$f\"/></Component>"
  done
  echo '</DirectoryRef>'
  echo '<ComponentGroup Id="CG.ffmpeg">'
  for n in $(seq 1 "$i"); do echo "<ComponentRef Id=\"ff$n\"/>"; done
  echo '</ComponentGroup></Fragment></Wix>'
} > "$WORK/ffmpeg.wxs"
wixl -a x64 -D Version="$VERSION" -D ExePath="$WORK/archcast.exe" -D FfmpegDir="$WORK/ffbundle" \
  -o "$OUT/archcast-$VERSION-x64.msi" packaging/windows/archcast-wixl.wxs "$WORK/ffmpeg.wxs"

(cd "$OUT" && sha256sum "archcast-$VERSION-x64.msi" "archcast-$VERSION-portable.exe" > SHA256SUMS.txt)
echo
ls -la "$OUT"
cat "$OUT/SHA256SUMS.txt"
