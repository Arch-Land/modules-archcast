# archcast prototype (closed alpha, two testers only)

Quick-and-dirty screen sharing between two people. Not for distribution.

- **Share:** Windows (ffmpeg `gdigrab`) or Arch/Hyprland (`wf-recorder`)
- **Watch:** `ffplay` window on either OS (or `record` to a file)
- **Two-way:** run `share` and `view` at the same time on different ports
- **Direct P2P:** no servers, no relays. The tool punches through both home NATs itself
  (UDP, clock-synced port hopping on ports `N..N+7`), then ffmpeg ↔ ffplay talk **SRT**
  directly to each other
- **Only you two:** the stream is AES-256 encrypted with a shared passphrase. A wrong
  passphrase means the connection is refused. Packets from any IP other than `--peer`
  are dropped

Zero crates: just Rust std plus external `ffmpeg`/`ffplay` (and `wf-recorder` to share from Linux).

## One-time setup

**Agree on a secret** (10–64 characters) and send it to each other privately, e.g.
`openssl rand -base64 24`. Then each person looks up their public IP (https://ifconfig.me)
and sends it to the other.

**Arch (watcher / optional sharer):**

```bash
sudo pacman -S --needed ffmpeg wf-recorder rust
```

```bash
cargo build --release
```

```bash
./target/release/archcast-proto doctor
```

**Windows (sharer / optional watcher):**

1. Install ffmpeg (the *full* build, it includes SRT and ffplay):
   `winget install Gyan.FFmpeg`, then open a **new** terminal.
2. Get `archcast-proto.exe`: download the `archcast-windows` zip from the latest
   `windows-build` run on GitHub Actions (it contains the exe and `share.bat`/`view.bat`),
   or cross-compile it on Arch (see below).
3. Edit `share.bat` (and `view.bat` if you want two-way): set `PEER` to the Arch user's public
   IP and `ARCHCAST_KEY` to the secret. Double-click.
4. Windows Firewall will ask about `archcast-proto.exe`: **allow** it (private + public networks
   if it's a laptop on public Wi-Fi).

Both PCs' clocks must be synced (Windows and Arch do this by default with NTP; on Arch check
`timedatectl` shows `System clock synchronized: yes`). `doctor` prints the clock so you can compare.

## Use

Start both sides within a minute or so of each other; order doesn't matter. Connecting usually
takes 5–30 s. The logs show `[link] direct path OPEN` when the P2P path is up.

**Windows shares, Arch watches:**

```bat
:: Windows (or just double-click share.bat)
set ARCHCAST_KEY=the-shared-secret
archcast-proto.exe share --peer ARCH.PUBLIC.IP --port 7001
```

```bash
ARCHCAST_KEY='the-shared-secret' ./target/release/archcast-proto view --peer WINDOWS.PUBLIC.IP --port 7001
```

**Arch shares, Windows watches** (at the same time as above = two-way):

```bash
ARCHCAST_KEY='the-shared-secret' ./target/release/archcast-proto share --peer WINDOWS.PUBLIC.IP --port 7101 --output DP-1
```

```bat
:: Windows (or double-click view.bat)
archcast-proto.exe view --peer ARCH.PUBLIC.IP --port 7101
```

Hyprland asks once for screencopy: choose **Allow until the app exits**. `--output` is the
monitor name from `hyprctl monitors` (needed with more than one monitor).

Useful options (`archcast-proto --help` for all):

| option | meaning |
|---|---|
| `--region 1920x1080+1920+0` | Windows: share only one monitor (size + offset) |
| `--fps 30` / `--bitrate 4M` / `--max-width 1920` | quality vs. upload bandwidth |
| `--latency 300` | ms of buffer for retransmits; raise on bad connections |
| `--test-source` | send a test pattern instead of the screen (connectivity check) |
| `record --out file.mkv` | save the stream instead of / in addition to watching |
| `--dry-run` | print the ffmpeg/ffplay commands |

## If it doesn't connect

1. Same `--port` and same `ARCHCAST_KEY` on both sides? Correct public IPs?
2. Clocks in sync (compare `doctor` output, must be within ~2 s)?
3. Try `--test-source` on the sharer to rule out capture problems.
4. Some NATs (mobile/CGNAT, "symmetric" NAT) can't be punched. Options, no relay involved:
   - forward the UDP ports `7001-7008` and `7101-7108` on **one** router to that PC, or
   - both join the same Tailscale/ZeroTier network and use those IPs as `--peer`.
5. Behind two routers (ISP modem + own router)? Try `ARCHCAST_PUNCH_TTL=4` on that side.

## Cross-compile the Windows exe on Arch

```bash
sudo pacman -S --needed mingw-w64-gcc && rustup target add x86_64-pc-windows-gnu
```

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

Result: `target/x86_64-pc-windows-gnu/release/archcast-proto.exe` (send it together with
`windows/share.bat` and `windows/view.bat`).

## How it works

```
ffmpeg (SRT listener) ─ 127.0.0.1 ─ archcast UDP :70xx ══ internet, direct ══ archcast UDP :70xx ─ 127.0.0.1 ─ ffplay (SRT caller)
```

- Every 12 s both sides move to the next port in `N..N+7` (picked from the wall clock), so they
  always try the same port at the same moment.
- In the first 3 s of each window, punch packets go out with a small TTL (default 3): they open
  our own NAT but expire before reaching the peer's router. An early unsolicited packet would
  make the peer's NAT pick a random port and the punch would fail.
- After that, full packets cross both NATs, each side locks onto the other, and from then on the
  tool just forwards opaque, encrypted SRT packets (keepalive every 1 s, re-punch after 10 s
  of silence).

Tested here with two Linux network namespaces behind two simulated stateful NAT routers
(late-joining peer, two-way at once, wrong key rejected).

## Local sandboxed test (Arch + Hyprland)

```bash
sudo pacman -S --needed bubblewrap wf-recorder ffmpeg alacritty rust jq
```

```bash
./run-test.sh   # -> out/viewer.mp4 + out/frame-*.png
```

Runs share and record over the real link code (127.0.0.1 ↔ 127.0.0.2) inside a bubblewrap
sandbox with no network except loopback.

## Known limits (alpha)

- Video only, no audio, no remote control.
- Windows capture is `gdigrab` (CPU); fine for 1080p30 on most PCs.
- The secret is visible in the process list on each PC (it's in the ffmpeg command line).
- Bandwidth: ~4 Mbit/s upload by default for the sharer.
