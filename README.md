# archcast

Direct, encrypted screen sharing between **two** PCs: Windows and/or Arch Linux (Hyprland and
other wlroots compositors). One program does both, with a small window or from the command line.

- **Direct P2P:** no servers, no relays, no accounts. archcast punches through both home routers
  itself, and the video goes straight from one PC to the other.
- **Only you two:** you share one secret key. The connection only opens after the other side
  proves it has that key, and the video is AES-256 encrypted with a value derived from it.
  Packets from any other IP are dropped.
- **Two-way:** both of you can share and watch at the same time over the same connection.
- **With sound:** what you hear on your PC (all its sound output) goes along with your screen, in
  sync. Turn it off with **Share my computer's sound** in the window or `--no-audio`.
- **Uses the GPU when it can:** it tests the NVIDIA, Intel and AMD video encoders (NVENC, Quick
  Sync, AMF on Windows; VAAPI, NVENC on Linux) and uses the first one that works, otherwise the
  CPU (x264). On Windows it also captures through the GPU (Desktop Duplication).
- **Least privilege:** archcast never asks for admin rights. Only the Windows MSI installer asks,
  once, to install into Program Files and add a firewall exception.

## Install

Get the files from the latest **GitHub Release**. Both PCs need the **same archcast version**.

**Windows:** everything is included (ffmpeg too); nothing else to install.

- `archcast-X.Y.Z-x64.msi`: installer. Asks for admin **once, to install only**: it puts the
  files in Program Files and adds a Windows Firewall exception, so Windows never shows a
  firewall prompt later. Adds Start menu and desktop shortcuts; uninstall from Settings > Apps.
- `archcast-X.Y.Z-portable.exe`: no install and no admin; just run it. The first start unpacks the
  bundled ffmpeg to `%LOCALAPPDATA%\archcast` (a few seconds, once). Windows may show its
  firewall prompt the first time; allowing it is optional.
- archcast is a normal Windows app: no console windows pop up (ffmpeg runs hidden); you only see
  archcast's window and the video window.

**Arch Linux:** prebuilt package from the release, or build it from your clone:

```bash
sudo pacman -U archcast-X.Y.Z-1-x86_64.pkg.tar.zst
```

```bash
cd packaging/arch && makepkg -si
```

Both pull in what is needed (ffmpeg, wf-recorder). `sudo pacman -R archcast` removes it.
If your pacman requires signed local packages, see [Signed local packages](#signed-local-packages-arch).

## First time: agree on a shared key

Do this once. In the window it's the **New key** button and the key field; on the command line:

1. Each of you makes a key and sends it to the other privately (an end-to-end encrypted chat):

   ```bash
   archcast key new
   ```

2. Agree on **one** of the two keys. Whoever uses the other person's key saves it:

   ```bash
   archcast key set
   ```

3. Both compare the **check code**. It is safe to read out loud; it must be the same on both PCs:

   ```bash
   archcast key show
   ```

The key is saved in `~/.config/archcast/settings.txt` (owner-only file) or
`%APPDATA%\archcast\settings.txt`. To change keys later, repeat these steps.

## Connect

**Window:** start `archcast` (Start menu / app launcher, or `archcast` with no arguments). Enter
your friend's IP, tick **Share my screen** and/or **Watch friend's screen**, click **Connect**.
Your friend does the same with your IP. The status turns green within about 5 to 30 seconds;
the friend's screen opens in its own window. You can untick Share or Watch while connected.
The window opens in a simple view; choose **Advanced view** for video quality, monitor, network,
and diagnostic settings. Defaults work well for most connections.

**Command line:** one command, with your friend's public IP (https://ifconfig.me shows yours):

```bash
archcast connect FRIEND_IP
```

That shares your screen and shows theirs. Your friend runs the same with your IP. Next time
`archcast connect` alone reuses the last IP. Ctrl+C disconnects (your friend sees it at once).

Only one direction:

```bash
archcast share FRIEND_IP
```

```bash
archcast view FRIEND_IP
```

```bash
archcast record FRIEND_IP --out their-screen.mkv
```

Your screen is only captured while your friend is watching. Closing the video window stops
watching. Your computer's sound is sent along (unless `--no-audio`); in the video window, `m`
mutes your friend's sound and `9`/`0` change its volume.

On Hyprland the first share asks once for screen capture: choose **Allow until the app exits**.
With several monitors, pick one with `--monitor DP-1` (names from `hyprctl monitors`). On
Windows `--monitor 1` picks the second monitor, or `--region 1920x1080+1920+0` a rectangle.

### Options

| option | meaning |
|---|---|
| `--encoder auto\|cpu\|nvenc\|qsv\|amf\|vaapi` | video encoder (default `auto`: the GPU if it works) |
| `--fps 30` / `--bitrate 4M` / `--max-width 1920` | quality vs. upload bandwidth |
| `--monitor S` | what to share: `auto`, `monitor:NAME` (Linux `DP-1`, Windows `0`, `1`...), `window:ID`, `follow-cursor` (the monitor the mouse is on) or `follow-focus` (the focused window). `archcast sources` lists them; the window has a picker that also works while connected |
| `--latency auto` | video buffer for retransmissions: `auto` (default) = about 4x the measured round trip, min 80 ms; or a fixed number of ms, e.g. `400` if the video stutters |
| `--port 7001` | base UDP port, same on both PCs (uses 7001-7008) |
| `--test-source` | send a test pattern and a beep instead of the screen and sound (connectivity check; the white bar and the beep come together when in sync) |
| `--no-audio` | don't send my computer's sound (`share`/`connect`; setting `audio=0`) |
| `--no-share` / `--no-view` | `connect` with one direction off at the start |
| `--upnp` | ask my router (UPnP) to forward UDP 7001-7008 to this PC while connected (opt-in; setting `upnp=1`, GUI: *Open the ports on my router automatically*) |

Defaults come from the settings file, which the window also edits. `archcast --help` lists
everything. `archcast doctor` (or **Check this PC** in the window) shows which tools and GPU
encoders work, and whether your sound can be captured.

### What you share, and permission

- The window asks **"Share your screen?"** the first time your friend wants to watch, each time
  you connect, showing exactly what they will see. Nothing is captured before you say yes.
- **What to share** picker: a monitor, one window, *follow my mouse* or *follow the focused
  window*. Switching while connected keeps the video going.
- **Hyprland:** windows are captured as their area on screen, so the window must be on a visible
  workspace (archcast tells you if it isn't). If Hyprland's permission system is on
  (`ecosystem:enforce_permissions`), Hyprland asks whether `wf-recorder` may capture the screen:
  answer Allow, or add `permission = /usr/bin/wf-recorder, screencopy, allow` to hyprland.conf.
- **Windows** has no system prompt for screen capture: archcast's own question is the safeguard.

## Chat and sharing secrets

While you are connected, the window shows a **chat** panel on the right. Your friend needs
archcast 0.5 or newer.

- **Encryption.** Each side makes fresh keys and combines two key exchanges: classic X25519
  and post-quantum ML-KEM-768. Breaking the chat takes breaking both. The exchange is
  authenticated with your shared key. Messages use ChaCha20-Poly1305 and are never written
  to disk or to the log.
- **Safety code.** Both windows show the same short code. If the codes differ, disconnect.
- **Self-destruct (opt-in).** Pick 30 s, 5 min or 1 hour before you send. When the time is
  up, the message is erased on both sides. Everything in the chat is erased when you
  disconnect.
- **Rotate keys.** Makes new keys at once and destroys every message on **both** sides.
  Your friend's side is forced to follow. **Ask to rotate** does the same, but only once
  your friend accepts.
- **Secrets** (passwords, keys). Switch to *🔑 Secret* and give it a label. The secret is
  shown as `••••••••` until you click **👁 Show**. **Copy** puts it on the clipboard and
  takes it off again after 30 s, or at once with **Clear clipboard**:
  - **Linux (Wayland):** uses `wl-copy` from wl-clipboard (`pacman -S wl-clipboard`). If
    your wl-copy supports it, the copy is marked as sensitive. Clearing empties the
    clipboard and the primary selection, if they still hold the secret, and deletes the
    secret from your **cliphist** history.
  - **Windows:** the copy is kept out of the clipboard history (Win+V) and the cloud
    clipboard. Clearing empties the clipboard if it still holds the secret. **Clear
    clipboard history** clears the whole Windows clipboard history.

## Updating

Click **Check for updates** in the window, or run:

```bash
archcast update
```

`archcast update --check` only tells you whether there is a newer version. Settings and the key
are kept. Both PCs should update, since they need the same version.

What happens, security first:

- archcast downloads the release's checksum list and its signature from this repository's GitHub
  Releases (HTTPS, with the operating system's own `curl`).
- The signature must be valid for the **archcast release key**, whose public half is built into
  archcast. Only the release workflow has the private half (a GitHub Actions secret). A release
  that isn't signed with it, was altered, or is not newer than yours (no downgrades) is refused
  before anything is installed.
- It downloads only the file this installation needs and checks it against the signed list.
- **MSI install:** runs the new MSI, which upgrades in place; Windows asks for admin once, for
  the installer only. **Portable exe:** replaces itself next to the old exe, no admin.
  **Arch package:** `sudo pacman -U` the verified package (sign it first if your pacman requires
  signed local packages, see below). A source build is updated with `git pull` and a rebuild.

Without `archcast update`, installing a newer MSI over the old one also upgrades in place.

### Release signing key (maintainers, once)

Before the first release, agree with the maintainers on one canonical Ed25519 release-signing key
pair and who will keep its private half. Do not generate separate keys: the public half is built
into archcast, so every release must be signed by the matching private half.

The designated maintainer generates the key on their own PC, never in CI or a shared machine:

```bash
openssl genpkey -algorithm ed25519 -out archcast-release-signing.pem
```

Derive the public half and have maintainers confirm it is the agreed key:

```bash
openssl pkey -in archcast-release-signing.pem -pubout -outform DER | tail -c 32 | base64 > packaging/release-signing.pub
```

Commit `packaging/release-signing.pub`, then add the **content** of
`archcast-release-signing.pem` as the repository secret `ARCHCAST_SIGNING_KEY` (Settings > Secrets
and variables > Actions). Do not commit or send the private key in chat; restrict access to the
secret and keep an encrypted offline backup. The release workflow checks that the secret matches
the committed public key and refuses to publish if it cannot produce a valid signature. If the
private key is ever lost or leaked, agree on a replacement key pair and update the committed
public key; copies built with the old key must then be updated by hand once.

## If it doesn't connect

1. Did you both click Connect / run the command, each with the **other's** public IP?
2. **"different key"**: the check codes differ. Agree on one key again (see above).
3. **"older archcast"**: install the same version on both PCs.
4. Clocks must agree within about 2 seconds (normal internet time sync is fine). Compare the
   clocks shown by `archcast doctor` or in the window (shown in UTC, the same in every time
   zone). On Windows, `tools/windows/use-arch-ntp.bat` points the clock at the same NTP servers
   as Arch Linux (it backs up the old settings; `restore-windows-ntp.bat` puts them back).
5. **Run `archcast nat-test`** (or **Test my connection** in the window) on both PCs. It asks two
   public STUN servers (Google, Cloudflare; they only learn your public IP) which address and
   port they see, and tells you whether your router keeps ports (hole punching works), changes
   them, or changes them per destination ("symmetric" NAT); whether your router is itself behind
   your ISP's NAT (carrier-grade NAT, common on mobile and some home connections); whether UPnP
   is available; and whether you have IPv6.
6. Some routers can't be punched through. Without any relay, make **one** side reachable:
   - **UPnP** (opt-in): `--upnp`, or *Open the ports on my router automatically (UPnP)* in the
     advanced settings. While connected, the router forwards UDP `7001-7008` to this PC; the
     forwards have a 15-minute lease, are renewed while archcast runs and removed when you
     disconnect (if archcast is killed they expire by themselves). Useless behind carrier-grade
     NAT (the test tells you).
   - or forward UDP `7001-7008` to that PC by hand in the router's settings,
   - or use **IPv6** if both of you have it: connect with each other's IPv6 address, no NAT at
     all (only the firewalls: allow UDP `7001-7008`),
   - or a VPN such as WireGuard/Tailscale/ZeroTier and those IPs (Tailscale and ZeroTier may fall
     back to their own relay servers when they can't connect directly; the stream stays
     end-to-end encrypted either way).
7. Behind two routers (ISP modem plus your own router)? Try `ARCHCAST_PUNCH_TTL=4` on that side.
8. Same port on both sides (`--port`, default 7001)?

`ARCHCAST_DEBUG=1` prints the ffmpeg commands archcast runs. With `--test-source`,
`ARCHCAST_TEST_CLOCK=1` stamps the sender's clock (ms) on the test pattern, to measure the delay
by comparing with the viewer's clock; `ARCHCAST_TEST_IMPAIR=20:1` delays outgoing packets by
20 ms and drops 1% (simulated bad connection). `ARCHCAST_TEST_STUN=host:port,...` and
`ARCHCAST_TEST_SSDP=host:port` point the connection test and UPnP at fake servers.

## Signed local packages (Arch)

If `pacman -U` says *package missing required signature*, your `pacman.conf` requires signed
local packages. Sign them with your own GPG key and trust that key once:

```bash
gpg --export --armor YOUR_KEY_FINGERPRINT > /tmp/my-pacman-key.asc
```

```bash
sudo pacman-key --add /tmp/my-pacman-key.asc
```

```bash
sudo pacman-key --lsign-key YOUR_KEY_FINGERPRINT
```

```bash
makepkg -f --sign --key YOUR_KEY_FINGERPRINT -si
```

For a downloaded package, check it against `SHA256SUMS.txt`, then sign it before installing:

```bash
gpg --detach-sign --local-user YOUR_KEY_FINGERPRINT archcast-X.Y.Z-1-x86_64.pkg.tar.zst
```

## How it works

```
my ffmpeg (SRT listener) ─┐                                          ┌─ friend's ffplay (SRT caller)
                          ├─ 127.0.0.1 ─ archcast ══ UDP, direct ══ archcast ─ 127.0.0.1 ─┤
my ffplay (SRT caller)  ──┘                                          └─ friend's ffmpeg (SRT listener)
```

- **Finding each other:** every 12 s both sides move to the next port in `7001..7008`, picked
  from the clock, so they always try the same port at the same moment. In the first 3 s of each
  window, packets go out with a small TTL: they open our own router but expire before reaching
  the friend's (an early unsolicited packet would make that router remap the port).
- **Proving the key:** the handshake packets carry an HMAC-SHA256 tag made with a key derived from
  the shared key and the current 12-second window. The link opens only on a valid tag from the
  friend's IP. A stranger, or a friend with a different key, never gets a link.
- **Two channels, one link:** each packet carries a one-byte channel tag, so both directions share
  the same punched port. The handshake packets double as keepalives and tell the other side what
  you are doing (sharing, watching, streaming).
- **Video:** SRT (AES-256, retransmissions, low latency) runs end-to-end between ffmpeg and ffplay.
  Its passphrase is derived from the shared key, so the key itself never appears in a command
  line or the process list.
- **Low delay:** the video buffer is sized from the round-trip time the link measures (about
  4x, min 80 ms), the encoder runs in zero-latency mode with a half-second rate buffer, nothing is
  held back for stream analysis, and the player shows each frame as soon as it is decoded. Over
  loopback the whole chain (capture, encode, encrypt, send, decode, display) measures about 200 ms;
  over the internet add the one-way trip and the buffer.
- **Sound:** Linux records the PulseAudio/PipeWire monitor of the default output (`pactl
  get-default-sink` + `.monitor`); Windows records the default output device in WASAPI loopback
  mode. archcast hands the sound to ffmpeg over a local socket, paced by the clock: gaps (nothing
  playing) become silence and anything more than 30 ms behind is dropped, so the sound never
  lags. Picture and sound are stamped with the same clock and go as Opus (low-delay mode, 10 ms
  frames, 128 kb/s) in the same stream; the viewer plays both as soon as they arrive. If the sound
  can't be captured, archcast says so once and sends video only.
- **Encoding:** H.264, low-latency settings, a keyframe every 2 s so a lost packet heals quickly.
  The first working encoder is picked by encoding a few test frames; if a GPU encoder fails
  mid-session, the next stream uses the CPU.

## Build from source

```bash
cargo build --release
```

```bash
cargo test
```

The Windows MSI and portable exe can also be built on Arch Linux (cross-compiled with MinGW,
MSI made by msitools' `wixl`; this MSI has no firewall exception):

```bash
sudo pacman -S --needed rustup mingw-w64-gcc msitools curl unzip zip
```

```bash
rustup target add x86_64-pc-windows-gnu
```

```bash
./packaging/windows/build-windows-on-linux.sh
```

Sandboxed local test on Arch + Hyprland (share and record over the real link, inside a
bubblewrap sandbox with only loopback networking; `ENCODER=cpu|vaapi` to force one):

```bash
sudo pacman -S --needed bubblewrap wf-recorder ffmpeg alacritty rust jq
```

```bash
./run-test.sh
```

## Making a release

From the GitHub website: **Actions > build > Run workflow**, then pick:

- `release-from-run` plus the run ID of a green build (the number in its URL): publishes that
  run's files as release `v<version>` **without rebuilding**.
- `build-and-release`: builds and tests everything, then publishes.
- `build`: builds and tests only.

The release has the MSI, the portable exe, the Arch package and `SHA256SUMS.txt`. The tag must
match `version` in `Cargo.toml` and `pkgver` in `packaging/arch/PKGBUILD`; bump both for a new
version. Pull requests are built once, right before merging: add the `run-ci` label.

## Limits

- Exactly two people; no remote control.
- Sound is what the whole PC plays (one app can't be picked); the default output device at the
  time the stream starts. Changing the sound setting takes effect at the next Connect.
- The viewer's sound output adds its own delay (typically 40-100 ms with ffplay); the sound can
  arrive slightly after the picture.
- Watching uses the CPU to decode (cheap for H.264). Hardware decoding is not used.
- Linux sharing needs a wlroots compositor (Hyprland, Sway, ...); GNOME/KDE are not supported.
- On Linux with a GPU encoder, `--max-width` is not applied (the screen is sent at full size).
- From a Windows terminal the prompt returns at once (archcast is a GUI-subsystem exe); use
  `start /wait archcast.exe ...` to wait for it.
- The Windows builds ship ffmpeg (GPL, from BtbN/FFmpeg-Builds); its license is installed as
  `FFMPEG-LICENSE.txt`.
- Protocol version 2: archcast 0.2 and newer do not talk to 0.1.
- `archcast update` needs this repository's releases to be public.
