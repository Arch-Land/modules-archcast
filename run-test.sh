#!/usr/bin/env bash
# Automated, sandboxed local test for archcast.
# 1. Opens Alacritty (outside the sandbox: it's your trusted terminal) echoing phrases.
# 2. Runs share + record inside ONE bubblewrap sandbox, talking over the real P2P link code
#    (127.0.0.1 <-> 127.0.0.2, encrypted SRT, hole-punch logic):
#    - own network namespace: only loopback exists, no route to the outside
#    - read-only system, no $HOME, only the Wayland socket and ./out are exposed
#    - no new privileges, all namespaces unshared, dies with this script
# 3. Leaves out/viewer.mp4 (what the viewer received) + out/frame-*.png snapshots.
set -euo pipefail
# Ctrl+C anywhere: everything in the sandbox dies with us (--die-with-parent).

DUR=${DUR:-12}                 # seconds to record
HERE=$(cd "$(dirname "$0")" && pwd)
BIN="$HERE/target/release/archcast"
OUT="$HERE/out"
: "${WAYLAND_DISPLAY:?run from your Hyprland session}"
WL_SOCK="$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"

for t in bwrap wf-recorder ffmpeg alacritty cargo hyprctl jq; do
  command -v "$t" >/dev/null || { echo "missing: $t (pacman -S bubblewrap wf-recorder ffmpeg alacritty rust jq)"; exit 1; }
done

# Capture the focused monitor (where Alacritty opens). Override: OUTPUT=DP-1 ./run-test.sh
# Encoder: auto (GPU if it works). Force one: ENCODER=cpu|vaapi|nvenc ./run-test.sh
OUTPUT=${OUTPUT:-$(hyprctl -j monitors | jq -r '.[] | select(.focused) | .name')}
echo "capturing output: $OUTPUT"

cargo build --release --locked --manifest-path "$HERE/Cargo.toml"
rm -rf "$OUT" && mkdir -p "$OUT"

# Visible phrases on screen, one per second, then the window stays until test ends.
alacritty --title archcast-test -e bash -c '
  for p in "archcast PoC: hello from the sharer" "phrase 2: loopback only, sandboxed" \
           "phrase 3: no telemetry, no servers" "phrase 4: $(date -Is)" "phrase 5: done"; do
    echo "$p"; sleep 2; done; sleep 30' &
TERM_PID=$!
trap 'kill $TERM_PID 2>/dev/null || true' EXIT
sleep 1.5   # let the window map

bwrap \
  --unshare-all --die-with-parent --new-session --cap-drop ALL --clearenv \
  --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib /lib64 --symlink usr/bin /bin \
  --ro-bind /etc/ld.so.cache /etc/ld.so.cache \
  --proc /proc --dev /dev --dev-bind-try /dev/dri /dev/dri --ro-bind-try /sys/dev/char /sys/dev/char --ro-bind-try /sys/devices /sys/devices --tmpfs /tmp \
  --ro-bind "$BIN" /app/archcast \
  --bind "$WL_SOCK" "/run/wl/$WAYLAND_DISPLAY" \
  --bind "$OUT" /out \
  --setenv PATH /usr/bin --setenv XDG_RUNTIME_DIR /run/wl --setenv WAYLAND_DISPLAY "$WAYLAND_DISPLAY" \
  --setenv ARCHCAST_KEY "sandbox-test-key-$RANDOM$RANDOM" --setenv ARCHCAST_CONFIG /tmp/archcast.txt \
  /usr/bin/bash -c "
    /app/archcast share 127.0.0.2 --bind 127.0.0.1 --seconds $DUR --monitor $OUTPUT --encoder ${ENCODER:-auto} &
    sleep 0.5
    /app/archcast record 127.0.0.1 --bind 127.0.0.2 --out /out/viewer.mp4
    wait
  "

# Snapshots every 2 s from what the viewer received.
ffmpeg -loglevel error -i "$OUT/viewer.mp4" -vf fps=0.5 "$OUT/frame-%02d.png"
echo "done: $OUT/viewer.mp4 and $(ls "$OUT"/frame-*.png | wc -l) PNG snapshots"
