# archcast prototype (throwaway, local only)

Quick-and-dirty share + view prototype. Not for distribution.

- `share [frames]` – captures the Wayland output with `grim`, streams PPM frames to `127.0.0.1:7777`
- `view` – live window via `ffplay`
- `record [out.mp4]` – viewer that writes what it receives to MP4

Automated sandboxed test (bubblewrap, loopback-only net namespace, read-only system, no $HOME):

```bash
sudo pacman -S --needed bubblewrap grim ffmpeg alacritty rust
./run-test.sh   # -> out/viewer.mp4 + out/frame-*.png
```

No telemetry, no servers, no persistence. Rust edition 2024, zero crates.
