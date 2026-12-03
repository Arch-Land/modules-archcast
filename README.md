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

One program for both OSes: a small GUI (egui) or the command line. Video is handled by external
`ffmpeg`/`ffplay` (and `wf-recorder` to share from Linux); the only Rust dependency is the GUI.

## Install

Get the files from the latest **GitHub Release** of this repo.

**Windows**

- `archcast-X.Y.Z-x64.msi`: installer, adds Start menu + desktop shortcuts. Or
- `archcast-X.Y.Z-portable.exe`: no install, just run it from anywhere.
- ffmpeg is required: click **Install ffmpeg (winget)** in the app (or run
  `winget install Gyan.FFmpeg`), then **Check tools**. Putting `ffmpeg.exe` + `ffplay.exe` next
  to the portable exe also works.
- Windows Firewall asks about `archcast.exe` the first time: **allow** it.

**Arch Linux**

Prebuilt package from the release:

```bash
sudo pacman -U archcast-X.Y.Z-1-x86_64.pkg.tar.zst
```

Or build + install from your clone (pacman tracks it, `sudo pacman -R archcast` removes it):

```bash
cd packaging/arch && makepkg -si
```

To share from Hyprland/Sway you also need:

```bash
sudo pacman -S --needed wf-recorder
```

Or just run from the clone without installing: `cargo run --release` (GUI) or
`cargo run --release -- view --peer IP` (CLI).

## Use the GUI

Start `archcast` (Start menu / app launcher, or `archcast` in a terminal with no arguments).

1. **Friend's IP**: their public IP (https://ifconfig.me) or Tailscale IP.
2. **Shared key**: click *Generate* on one PC, send it privately, paste it on the other.
3. **Role**: one of you picks **A**, the other **B** (this pairs the ports for two-way).
4. **Start sharing** and/or **Start watching**. The status turns green
   (*connected (direct P2P, encrypted)*) within ~5–30 s; the video opens in its own window.

Settings (including the key) are saved in `%APPDATA%\archcast\settings.txt` /
`~/.config/archcast/settings.txt`. Both PCs' clocks must agree within ~2 s; the GUI shows yours.

## Use the command line

Same program with arguments (`archcast --help`). Role A = shares on 7001 and watches on 7101,
role B the other way round.

**Windows shares, Arch watches:**

```bat
set ARCHCAST_KEY=the-shared-secret
archcast.exe share --peer ARCH.PUBLIC.IP --port 7001
```

```bash
ARCHCAST_KEY='the-shared-secret' archcast view --peer WINDOWS.PUBLIC.IP --port 7001
```

**Arch shares, Windows watches** (at the same time as above = two-way):

```bash
ARCHCAST_KEY='the-shared-secret' archcast share --peer WINDOWS.PUBLIC.IP --port 7101 --output DP-1
```

```bat
archcast.exe view --peer ARCH.PUBLIC.IP --port 7101
```

Hyprland asks once for screencopy: choose **Allow until the app exits**. `--output` is the
monitor name from `hyprctl monitors` (needed with more than one monitor).
`packaging/windows/share.bat` / `view.bat` are double-click wrappers for the CLI.

Useful options:

| option | meaning |
|---|---|
| `--region 1920x1080+1920+0` | Windows: share only one monitor (size + offset) |
| `--fps 30` / `--bitrate 4M` / `--max-width 1920` | quality vs. upload bandwidth |
| `--latency 300` | ms of buffer for retransmits; raise on bad connections |
| `--test-source` | send a test pattern instead of the screen (connectivity check) |
| `record --out file.mkv` | save the stream instead of watching |
| `--dry-run` | print the ffmpeg/ffplay commands |

## If it doesn't connect

1. Same `--port` and same `ARCHCAST_KEY` on both sides? Correct public IPs?
2. Clocks in sync (compare `doctor` output, must be within ~2 s)?
3. Try `--test-source` on the sharer to rule out capture problems.
4. Some NATs (mobile/CGNAT, "symmetric" NAT) can't be punched. Options, no relay involved:
   - forward the UDP ports `7001-7008` and `7101-7108` on **one** router to that PC, or
   - both join the same Tailscale/ZeroTier network and use those IPs as `--peer`.
5. Behind two routers (ISP modem + own router)? Try `ARCHCAST_PUNCH_TTL=4` on that side.

## Making a release

Bump `version` in `Cargo.toml` and `pkgver` in `packaging/arch/PKGBUILD` (CI checks they match),
then push a tag `vX.Y.Z`. The `build` workflow builds the MSI, the portable exe and the pacman
package, installs each one as a smoke test, and publishes them as a GitHub (pre)release.
Every push to `develop` builds the same files as workflow artifacts.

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
- On Windows the exe is a console program: double-clicking it briefly flashes a console window
  before the GUI opens.
- Windows capture is `gdigrab` (CPU); fine for 1080p30 on most PCs.
- The secret is visible in the process list on each PC (it's in the ffmpeg command line).
- Bandwidth: ~4 Mbit/s upload by default for the sharer.
