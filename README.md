# archcast

Direct, end-to-end encrypted screen sharing, sound and chat between **two** computers:
Windows 11 and/or Arch Linux (Hyprland and other wlroots compositors). One program, with a
window or from the command line. No accounts, no servers in the middle.

| | |
|---|---|
| **Private** | Every connection starts a fresh hybrid key exchange, **X25519 + ML-KEM-1024** (post-quantum, NIST FIPS 203), authenticated with a key only you two share. Video, sound and chat are encrypted by archcast (ChaCha20-Poly1305) before they leave the PC. Nothing is sent before the keys exist. |
| **Direct** | archcast punches through both home routers itself; the stream goes straight from one PC to the other. When routers refuse, Tailscale (built-in setup) or UPnP can help. |
| **Two-way, with sound** | Both of you can share and watch at once. The computer's sound goes along, in sync. |
| **Fast** | Up to **4K and 240 fps**, in H.264, HEVC or AV1, with GPU encoding (NVENC, Quick Sync, AMF, VAAPI). **Quality profiles** are measured on both PCs and over your connection, and archcast names the bottleneck when one can't keep up. The encryption costs a tiny fraction of one CPU core, even at 300 Mbit/s. |
| **Chat and secrets** | Encrypted chat with optional self-destruct, key rotation that wipes both sides, and secret sharing with a reveal button and automatic clipboard clearing. |
| **Least privilege** | archcast never runs as administrator. Admin is asked only to install (MSI, Arch package, Tailscale). |

## Contents

- [Install](#install)
- [First start: the shared key](#first-start-the-shared-key)
- [Connect](#connect)
- [What you share, and permission](#what-you-share-and-permission)
- [Voice chat](#voice-chat)
- [Chat and secrets](#chat-and-secrets)
- [Quality profiles and performance](#quality-profiles-and-performance)
- [Plugins (opt-in)](#plugins-opt-in)
- [Clocks](#clocks)
- [Settings](#settings)
- [Logs and privacy](#logs-and-privacy)
- [If it doesn't connect](#if-it-doesnt-connect) (Tailscale, UPnP, NAT test)
- [Security design](#security-design)
- [Updating](#updating)
- [Command line](#command-line)
- [Build, test, release](#build-test-release)
- [Limits](#limits)

## Install

Get the files from the latest **GitHub Release**. Both PCs need archcast **0.5 or newer**.

**Windows 11** (ffmpeg included, nothing else to install):

- `archcast-X.Y.Z-x64.msi`: installer. Asks for admin **once, to install only** (Program Files and
  a Windows Firewall exception). Start menu and desktop shortcuts; uninstall from Settings > Apps.
- `archcast-X.Y.Z-portable.exe`: no install, no admin. The first start unpacks the bundled ffmpeg
  to `%LOCALAPPDATA%\archcast`. Windows may ask about the firewall once; allowing it is optional.

No console windows ever open; you see archcast's window and the video window.

**Arch Linux:**

```bash
sudo pacman -U archcast-X.Y.Z-1-x86_64.pkg.tar.zst
```

or build the package from a clone:

```bash
cd packaging/arch && makepkg -si
```

Dependencies (ffmpeg, wf-recorder) come along. For secret sharing install `wl-clipboard` too
(and optionally `cliphist`). If your pacman requires signed local packages, see
[Signed local packages](#signed-local-packages-arch).

## First start: the shared key

Both PCs need the same **shared key**. It proves who is who; the encryption keys themselves are
new for every connection.

1. Open **Settings > Privacy & security**. One of you clicks **Create a key**, then **Copy**
   (the copy is kept out of clipboard history) and sends it through a private, end-to-end
   encrypted channel.
2. The other pastes it into the same field.
3. Both compare the **check code** shown under the key. It is safe to read out loud and must be
   identical.

Command line: `archcast key new`, `archcast key set`, `archcast key show`.

The key is stored in `~/.config/archcast/settings.txt` (readable by you only) or
`%APPDATA%\archcast\settings.txt`.

## Connect

1. Start **archcast**.
2. On **Home**, enter your friend's address: their public IP (https://ifconfig.me shows yours),
   their local IP on the same network, or their Tailscale address (pick it from the
   **From Tailscale** list).
3. Choose **Share my screen** and/or **Watch my friend's screen**, and what to share.
4. Click **Connect**. Your friend does the same with your address.

Within about 5-30 seconds the status turns green. The **Status** card shows the round trip, what
each side is doing, and the encryption: `end-to-end (X25519 + ML-KEM-1024, ChaCha20-Poly1305)`,
the key number and a **safety code**. Both windows show the same safety code; if they don't,
disconnect. Your friend's screen opens in its own window. Share and Watch can be switched while
connected.

In the video window: `m` mutes your friend's sound, `9`/`0` change its volume, `f` toggles full
screen. Closing it stops watching.

## What you share, and permission

- When your friend wants to watch, archcast asks **"Share your screen?"** (each connection),
  showing exactly what they will see. Nothing is captured before you say yes, and only while they
  watch.
- **What to share:** a monitor, a workspace (Hyprland), an app (its newest window), one window,
  a browser tab (Firefox, Chrome, Chromium, Edge, Brave, Vivaldi, Opera), *follow my mouse*,
  *follow the focused window*, or **No picture** (sound only). Switching while connected keeps the
  video going. A tab is found by its browser window title, so it is shared only while it is the tab
  in front; whenever a chosen workspace, app, window or tab is not on screen, sharing **pauses**
  (black) rather than showing something else. `archcast sources` lists them all.
- **What to hear:** Settings → Sound lets you tick none, one or several: the whole PC, your
  microphone, single apps, or single streams such as one browser tab's sound. They are mixed
  together. Sound and picture are chosen separately, so you can share a tab's sound without its
  picture or the reverse. `archcast sounds` lists them (`--audio-from "app:firefox|mic"`).
  Linux uses a private PipeWire sink that is removed when sharing stops; Windows uses per-app
  loopback (Windows 10 2004 or newer). No admin rights are needed.
- **Voice calls (Discord & co.):** if you talk on Discord while you share, your friend's voice
  comes out of your PC, and "Everything I hear" would send it straight back: they would hear
  themselves. So by default "Everything I hear" leaves out **voice chat apps** (Discord, Vesktop,
  TeamSpeak, Mumble, Zoom, Teams, Slack, Skype, Signal, Telegram, WhatsApp, Element, Guilded, and
  Chromium's WebRTC voice engine) **and archcast's own players** (the friend's video window and
  voice chat). Settings → Sound → *Voice calls* edits the list or turns it off
  (`--audio-exclude "discord|mumble"`, `--no-audio-isolation`). An app you tick by name is always
  shared. How: on Windows every app that plays sound is recorded on its own (process loopback)
  and mixed, new apps join within a second or two; on Linux the apps' streams are linked into the
  private PipeWire sink instead of recording the output device. A call in a **browser tab** is the
  same app as the video in the next tab: use the desktop app for the call, or share only the
  video's tab (`stream:` pick). If per-app recording isn't possible (Windows older than 10 2004,
  Linux without `pw-link`), archcast says so and shares everything you hear.
- **Hyprland:** windows are captured as their area on screen, so the window must be on a visible
  workspace (archcast tells you if it isn't). If Hyprland's permission system is on
  (`ecosystem:enforce_permissions`), allow wf-recorder when asked, or add
  `permission = /usr/bin/wf-recorder, screencopy, allow` to hyprland.conf. A wrong monitor name is
  reported with the list of connected monitors.
- **Windows** has no system prompt for screen capture; archcast's own question is the safeguard.

## Voice chat

Turn on **Voice chat** on the Home page (or connect with `--voice`) to talk while connected, with
or without screen sharing. **Mute** closes the microphone at once.

- **Off at every start.** Your microphone is opened only while voice chat is on and you are not
  muted. You hear your friend only while you have voice chat on too, like joining a call.
- **End-to-end encrypted like the video.** Opus (speech mode, 32 kbit/s, 20 ms packets) is sealed
  packet by packet with the post-quantum session keys (ChaCha20-Poly1305, keys from X25519 +
  ML-KEM-1024, replay protection). Nothing is sent before those keys exist, and nothing in the clear.
- **Local hardening.** Between archcast and ffmpeg/ffplay, sound only travels on 127.0.0.1.
  archcast relays only packets from ffmpeg's own port, and checks every packet from the friend
  (authentic, fresh, Opus, small) before playing it.
- **Nothing is kept.** Nothing is recorded or logged. The small session file for the player lives in
  a private temporary folder that is deleted when voice chat stops.

## Chat and secrets

Open **Chat** while connected. The chat exists only for the connection: nothing is written to
disk, and everything is destroyed when you disconnect.

- **Self-destruct (opt-in):** choose 30 s, 5 min or 1 hour before sending (default in Settings).
  The message disappears on both sides when its time is up.
- **Rotate keys:** new keys immediately; every message is destroyed on **both** sides, and your
  friend's side is forced to follow. The video and sound switch to the new keys without
  stopping. **Ask to rotate** does the same once your friend accepts.
- **Secrets** (passwords, keys, codes): switch to **Secret**, add a label, send. Secrets show as
  `••••••••` until you click **Show**. **Copy** puts it on the clipboard and takes it off again
  after 30 s (Settings), or at once with **Clear clipboard**.
  - **Arch Linux (Wayland):** via `wl-copy`, marked sensitive where your wl-clipboard supports
    it. Clearing empties the clipboard and the primary selection (only if they still hold the
    secret) and deletes it from **cliphist**.
  - **Windows 11:** the copy is excluded from the clipboard history (Win+V) and the cloud
    clipboard. Clearing empties the clipboard if it still holds the secret. **Clear clipboard
    history** empties the whole Windows clipboard history.

## Quality profiles and performance

**Settings > Video** lists profiles from light to heavy:

| Profile | Format | Bitrate |
|---|---|---|
| Desktop 1080p30 | H.264 | 6 Mbit/s |
| Low bandwidth 1080p60 | AV1 | 8 Mbit/s |
| Smooth 1080p60 | HEVC | 12 Mbit/s |
| Competitive 1080p144 | HEVC | 30 Mbit/s |
| Competitive 1080p240 | HEVC | 50 Mbit/s |
| Sharp 1440p120 | HEVC | 40 Mbit/s |
| 4K 60 | HEVC | 45 Mbit/s |
| 4K 120 | HEVC | 80 Mbit/s |
| 4K 240 (experimental) | HEVC | 150 Mbit/s |

Whether a profile works depends on both PCs and the connection, so archcast measures instead
of guessing:

1. **Run performance check** (both PCs, once; or `archcast check`): for every profile, how many
   frames per second this PC's encoder and decoder really reach, and the display's refresh rate.
2. Connect. Each PC sends its results to the other (end-to-end encrypted), so the sharer sees
   whether the *viewer* can decode and display the profile.
3. **Test connection speed** sends encrypted test data for 3 seconds and measures what arrives.

Each profile is then marked **recommended**, **runs well** or **limited**, with the bottleneck named
(e.g. "the viewer decodes only 90 fps", "the viewer's display shows only 144 Hz", "the connection
carries 60 Mbit/s, this needs about 100"). You can still pick any profile or set the values by hand.

Note: the video window decodes on the CPU, with as many threads as the stream needs (see below).
The check measures the decoder with exactly those threads; results from archcast before this
change were measured with all cores and could recommend more than the video window could play,
so **run the check again** on both PCs. A 12th-gen Core i5 handles 1080p240 and 4K60 in HEVC;
4K120 and above may need the check to confirm.

### Smooth video and sound (videos, games)

Desktop apps barely change from frame to frame; a YouTube video or a game changes everything,
all the time, so the stream runs at its full bitrate with large keyframes. archcast is built for
that:

- **Paced sending.** The sender spreads its packets at 1.5x the stream's bitrate instead of
  sending each keyframe at network-card speed; a home router or the provider would drop the end
  of such a burst. The first keyframe of a stream starts small, too.
- **Room to resend.** The video buffer is about 4x the round trip + 160 ms (at least 240 ms), so a
  lost packet can be sent again before its picture is due. Game mode keeps it small instead.
- **Big socket buffers** on every UDP socket on the way (8 MB), so a burst is never lost inside
  the PC. Linux limits these to `net.core.rmem_max`; the Arch package raises that limit
  (`/usr/lib/sysctl.d/60-archcast.conf`), and archcast tells you if it is too low.
- **Gapless sound.** Every captured sound passes a small jitter buffer (40 ms) that absorbs the
  late, bursty deliveries of a busy PC and follows the sound card's clock without clicks; the
  sound track's timestamps count samples, so ffmpeg never inserts or drops sound.
- **Picture and sound in sync** in the video window: the sound is the clock and each picture
  waits for it (a picture that comes too late is skipped instead of piling up). The sound is held
  back just as long as the picture needs to be encoded and decoded (about 65 ms at 1080p60,
  150 ms at 4K60). The window never stops reading because the decoder is busy, so the sound never
  starves.
- **Enough decoder threads** for the stream (about 2 at 1080p30, 3 at 1080p60, 8 at 4K60): before,
  the video window decoded on one core, which is too slow for 4K or fast motion and made both
  picture and sound stall. The sharer tells the viewer its format (encrypted) before it starts.

Watching together this way adds about a quarter of a second compared with game mode; you will
hear the friend on Discord a little before you see the video react, which is normal.

## Clocks

The two PCs find each other on a schedule that changes every 12 seconds, so their clocks must
agree within a few seconds. Before connecting, archcast reads the time from **GitHub over HTTPS**
(the same server it uses for signed updates; TLS authenticates it, nothing about you is sent) and,
if this PC's clock is off, uses the corrected time **itself**. The system clock is never changed,
so no admin rights are needed. While connected, both PCs compare clocks over the encrypted link;
the Home page shows both. Turn it off in Settings > Connection, or `--no-time-check`;
`archcast clock` checks on demand.

## Plugins (opt-in)

Settings → Plugins (or `archcast plugins`). Plugins switch on extra features that are off by
default. A plugin is a small settings file, never code. It is published with each release, listed
in the release's signed `SHA256SUMS.txt` and checked with the archcast release key, just like
updates. The check runs again at every start, so a changed file is ignored. Plugins are installed
for your user only (no admin) and stay **off until you tick them**. End-to-end encryption always
stays on.

- **gamemode:** lowest delay for games. The video buffer is about 2.5× the round trip (min 40 ms)
  instead of 4× + 160 ms, packets aren't paced, every picture is shown the moment it is decoded
  (sound and picture each play as they come), and NVENC uses its fastest preset. On a bad
  connection or with fast-moving pictures, expect more stutter: for watching videos, leave it off.
- **tailscale:** tailnet devices become contacts. Pick one next to the address field to connect.
  **Send a new key** / **Receive a key** creates a fresh shared key with a tailnet device inside
  archcast, so you never have to send the key through another app:
  - The receiver listens on its own Tailscale address only (TCP 7099), for one exchange, at most
    2 minutes, and answers only devices of its own tailnet.
  - The two PCs run a new X25519 + ML-KEM-1024 exchange inside Tailscale's encrypted tunnel. The
    key comes from both secrets and never crosses the network.
  - You both compare the check code. Only when you confirm that it matches is the key saved,
    together with the friend's address.
  - Later connections use the normal archcast handshake with that key, with or without Tailscale.

```
archcast plugins available
archcast plugin install gamemode
archcast plugin enable gamemode
```

## Settings

Saved automatically. Connection, video and sound settings apply at the next Connect.

| Tab | What's there |
|---|---|
| General | theme (dark, light, system), size, reset to defaults (keeps the key and address) |
| Connection | UDP port, UPnP, clock check, **Tailscale**: status, one-click install and login, your devices with **Use as friend** |
| Video | quality profiles, performance check, connection speed test; encoder, format (H.264, HEVC, AV1), frames per second (up to 240), bitrate (up to 250 Mbit/s), max width (up to 3840), video buffer, test pattern |
| Sound | which sounds to share; keep voice chat apps (Discord, ...) out so your friend doesn't hear themselves |
| Privacy & security | shared key, chat self-destruct default, clipboard clearing time, how your data is protected |
| Logging | log level, lines kept in memory, destroy the log now |

## Logs and privacy

The **Logs** page shows what archcast does (connection, capture, encoder, errors), with level
filter and search.

- Logs are **never written to disk**. Each line is encrypted in memory (ChaCha20-Poly1305) with a
  random key that exists only while archcast runs, and is decrypted only to be shown.
- The log is destroyed when the connection ends, when you close archcast, and at shutdown,
  restart or logout. **Destroy the log now** in Settings does it at any time.
- If a connection fails, the last error stays on the Home page after the log is destroyed.
- **Copy** on the Logs page puts the shown lines on the clipboard as plain text (for a bug
  report); avoid it if you don't need it.

## If it doesn't connect

1. Did you both click Connect, each with the **other's** address?
2. **"different key"**: compare the check codes; agree on one key again.
3. **"older archcast"**: both need 0.5 or newer.
4. **Clocks** must agree within a few seconds; archcast checks and corrects its own time (see
   [Clocks](#clocks)). If GitHub can't be reached, Tools > World clock shows UTC. On Windows, `tools/windows/use-arch-ntp.bat` points the clock at the Arch Linux
   NTP pool (`restore-windows-ntp.bat` undoes it).
5. **Tools > Test my connection** (or `archcast nat-test`) on both PCs: whether your router keeps
   ports (hole punching works), changes them per destination ("symmetric" NAT), whether you are
   behind your provider's NAT (CGNAT), and whether UPnP and IPv6 are available. It asks two public
   STUN servers which address they see; they learn only your public IP.
6. When the routers can't be punched through:
   - **Tailscale** (recommended): **Settings > Connection > Install Tailscale**.
     - *Arch Linux:* one polkit password prompt installs the package, starts `tailscaled` and
       makes you its operator, so nothing about Tailscale needs root afterwards.
     - *Windows 11:* installed with winget (Windows asks for permission once).
     - Then **Log in** (your browser opens Tailscale's login page). Your friend joins your
       tailnet (or you share your device with them), and you pick each other from
       **From Tailscale**. archcast's own encryption stays on inside Tailscale.
     - Command line: `archcast tailscale status|setup|login`.
   - **UPnP** (opt-in, Settings > Connection): the router forwards UDP 7001-7008 while connected
     (15-minute lease, renewed, removed on disconnect). Useless behind CGNAT.
   - Forward UDP 7001-7008 by hand, or use **IPv6** if both have it.
7. Behind two routers (provider modem + your own)? Try `ARCHCAST_PUNCH_TTL=4` on that side.
8. Same port on both sides (Settings > Connection, default 7001)?

## Security design

**Identity.** The shared key (random, 32 characters) authenticates both the link and every key
exchange. A stranger, or someone with a different key, never gets a connection. Packets from any
other IP are dropped.

**Session keys.** For every connection, and again at every rotation:

1. One side sends an offer: an ephemeral X25519 public key and an ephemeral **ML-KEM-1024**
   encapsulation key, tagged with HMAC-SHA256 under a key derived from the shared key, and time
   stamped (offers older than 60 s are refused).
2. The other side answers with its X25519 public key and the ML-KEM ciphertext, tagged the same
   way and bound to the offer.
3. Both run HKDF-SHA256 over both shared secrets (salted with the shared key, bound to the whole
   transcript). An attacker must break **both** X25519 and ML-KEM-1024, and know the shared key,
   to read anything. Ephemeral keys give forward secrecy: a stolen shared key does not unlock past
   sessions.

The handshake (about 1.6 KB per message) is split into pieces that fit any UDP path.

**Traffic.** From those secrets: one key and one IV per direction for the chat, and one per
direction for video and sound. Every packet is ChaCha20-Poly1305 with nonce = IV XOR counter;
forged, replayed or old-key packets are dropped (128-packet replay window for media). Video
inside also keeps SRT's AES-256 as a second layer. Nothing passes before the keys exist; a key
rotation pauses packets for one round trip.

**At rest.** Nothing but the settings file. Chat, secrets and logs live only in memory, are
zeroized when destroyed, and logs are encrypted even there.

**Updates.** Signed with the archcast release key (Ed25519); unsigned, altered or older releases
are refused. See [Updating](#updating).

**Privileges.** archcast runs as your user. Admin rights are requested only by installers.

Report security issues as described in [SECURITY.md](SECURITY.md).

## Updating

Click **About > Check for updates**, or:

```bash
archcast update
```

`archcast update --check` only checks. Settings and the key are kept; both PCs should update.

- archcast downloads the release's checksum list and its signature over HTTPS.
- The signature must be valid for the **archcast release key** built into archcast; a release that
  isn't signed with it, was altered, or is not newer (no downgrades) is refused before anything
  is installed.
- Only the needed file is downloaded and checked against the signed list.
- **MSI:** the new MSI upgrades in place (Windows asks for admin for the installer). **Portable
  exe:** replaces itself, no admin. **Arch package:** `sudo pacman -U` the verified package.

### Release signing key (maintainers)

The public half is in `packaging/release-signing.pub` and built into archcast; the private half
is the repository secret `ARCHCAST_SIGNING_KEY`, used only by the release workflow. Never commit
or send the private key. To create a replacement (only if lost or leaked), on a trusted PC:

```bash
openssl genpkey -algorithm ed25519 -out archcast-release-signing.pem
```

```bash
openssl pkey -in archcast-release-signing.pem -pubout -outform DER | tail -c 32 | base64 > packaging/release-signing.pub
```

### Signed local packages (Arch)

If `pacman -U` says *package missing required signature*, sign the package with your own GPG key
and trust that key once:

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
gpg --detach-sign --local-user YOUR_KEY_FINGERPRINT archcast-X.Y.Z-1-x86_64.pkg.tar.zst
```

## Command line

```bash
archcast connect FRIEND_IP
```

shares your screen and shows theirs (the video and sound are end-to-end encrypted exactly as in
the window; the chat is window-only). Ctrl+C disconnects. One direction only: `archcast share`,
`archcast view`, `archcast record FRIEND_IP --out file.mkv`.

| option | meaning |
|---|---|
| `--monitor S` | what to share: `auto`, `monitor:NAME` (Linux `DP-1`, Windows `0`, `1`…), `window:ID`, `follow-cursor`, `follow-focus` (`archcast sources` lists them) |
| `--encoder auto\|cpu\|nvenc\|qsv\|amf\|vaapi` | video encoder (default: the first GPU encoder that works) |
| `--fps 60` / `--bitrate 12M` / `--max-width 2560` | quality vs. upload (up to 240 fps, 250M, 3840) |
| `--codec h264\|hevc\|av1` | video format (HEVC/AV1: about half the bitrate for the same picture) |
| `--no-time-check` | don't compare the clock with GitHub's HTTPS time before connecting |
| `--latency auto` | video buffer: about 4x the round trip + 160 ms (min 240 ms), or fixed ms |
| `--audio-from L` / `--audio-exclude L` / `--no-audio-isolation` | which sounds; voice chat apps kept out of "everything I hear" (default list, see [Voice calls](#what-you-share-and-permission)); or keep nothing out |
| `--port 7001` | base UDP port, same on both PCs (uses 7001-7008) |
| `--no-audio` / `--no-share` / `--no-view` | turn parts off |
| `--upnp` | ask the router to forward the ports while connected |
| `--test-source` | test pattern and beep instead of screen and sound |

Other commands: `archcast doctor` (check ffmpeg, capture, sound, GPU encoders),
`archcast check [PROFILE]` (measure the quality profiles), `archcast clock`,
`archcast nat-test`, `archcast tailscale status|setup|login`, `archcast sources`,
`archcast key new|set|show`, `archcast update`. `archcast --help` lists everything.
`ARCHCAST_DEBUG=1` prints the ffmpeg commands.

## Build, test, release

```bash
cargo build --release
```

```bash
cargo test
```

Windows builds on Arch Linux (MinGW cross-compile, MSI via msitools' `wixl`):

```bash
sudo pacman -S --needed rustup mingw-w64-gcc msitools curl unzip zip
```

```bash
rustup target add x86_64-pc-windows-gnu
```

```bash
./packaging/windows/build-windows-on-linux.sh
```

Sandboxed end-to-end test on Arch + Hyprland (real link, bubblewrap, loopback only):

```bash
./run-test.sh
```

**Releases:** GitHub **Actions > build > Run workflow**: `build`, `build-and-release`, or
`release-from-run` with the run ID of a green build (publishes without rebuilding). The tag must
match `version` in `Cargo.toml` and `pkgver` in `packaging/arch/PKGBUILD`. Pull requests are
built on demand: add the `run-ci` label.

## Limits

- Exactly two people; no remote control.
- Sound: a call in a browser tab can't be told apart from a video in the same browser (see
  *Voice calls*); use the voice app's desktop version.
- Linux sharing needs a wlroots compositor (Hyprland, Sway…); GNOME/KDE are not supported.
- Watching decodes on the CPU: fine up to 1080p240 / 4K60 on current CPUs; run the check for more.
- The bitrate is fixed: if the connection carries less than the profile needs, it will stutter.
  Use **Test connection speed** and pick a profile marked *recommended*.
- Protocol 3: archcast 0.5 does not talk to 0.4 or older.
- The Windows builds ship ffmpeg (GPL, BtbN/FFmpeg-Builds); its license is installed as
  `FFMPEG-LICENSE.txt`.
