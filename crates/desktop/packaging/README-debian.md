# Newfoundsync — headless server `.deb` (Debian / Ubuntu)

This builds an **audio-only headless server** (no GUI; no screen video — Linux screen capture needs
a desktop session and ships in the [Flatpak](../../../flatpak/README.md) instead).
The Linux box serves the embedded web client over HTTPS + WebSocket; LAN browsers clock-sync and
play audio in lock-step. Audio comes from a browser **web-cast uplink** (`--capture web`, the
default in the bundled systemd unit) or a PulseAudio/PipeWire **monitor** (`--capture system`).

> **Must be built on Linux.** Cross-compiling from Windows/macOS isn't supported (ALSA/C deps).
> Build on the target box (or any Debian/Ubuntu machine of the same arch).

## 1. Build dependencies (Ubuntu 24.04 / 26.04)

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libasound2-dev libopus-dev libpulse-dev
# Rust toolchain (skip if already installed):
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
cargo install cargo-deb
```

The C deps: `libpulse-dev` (PipeWire/PulseAudio monitor capture — **the easiest one to miss, and the
build hard-fails without it**; Fedora: `pulseaudio-libs-devel`), `libopus-dev` (Opus, for
`audiopus_sys` — without it the crate builds Opus from vendored source and needs autotools), and
`libasound2-dev` (ALSA, for cpal). **No** libvpx / SVT-AV1 / NASM / CMake are needed — off Windows
the video encoders are behind opt-in features and aren't compiled here.

**For the optional graphical build** (`cargo deb -p newfoundsync` *with* default features = the
egui GUI), also install the display-stack dev libs:
```bash
sudo apt install -y libxkbcommon-dev libwayland-dev libgl1-mesa-dev \
  libxcb1-dev libx11-dev libxrandr-dev libxi-dev libxcursor-dev \
  libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
```
> Verified on Ubuntu 26.04 (rustc 1.96, cargo-deb 3.7): both build + install + run — headless
> `.deb` ≈ 2.7 MB, graphical ≈ 7.7 MB.

## 2. Get the code onto the box

```bash
git clone https://github.com/ahurshey/newfoundsync
# — or copy your working tree over (no build artefacts):
rsync -av --exclude target --exclude vcpkg_installed ./newfoundsync/ user@server:~/newfoundsync/
```

## 3. Build the `.deb`

```bash
cd newfoundsync
cargo deb -p newfoundsync --no-default-features
```

The `.deb` lands in `target/debian/` named for the **current** crate version — don't hardcode it,
just read it back (this doc used to pin `0.0.1`, so every copy-pasted command below it failed after
the first release):

```bash
DEB=$(ls -t target/debian/newfoundsync_*_amd64.deb | head -1)
echo "$DEB"
```

`--no-default-features` drops the `gui` feature (so no `eframe`/X11/Wayland/GL). Build *with* the
GUI only if you really want it — you'd then also need the X11/Wayland/GL `-dev` packages.

## 4. Install + run

```bash
sudo apt install "./$DEB"              # $DEB from the previous step
sudo systemctl enable --now newfoundsync
systemctl status newfoundsync
journalctl -u newfoundsync -f          # logs + the connect URL
sudo ufw allow 47000/tcp               # open the port if a firewall is on
newfoundsync --version                 # confirm which build is installed
```

Open `https://<server-ip>:47000` in a LAN browser and accept the self-signed cert once
(WebCodecs requires a secure context, even on a LAN IP).

## Notes / gotchas

- **Audio source.** The unit defaults to `--capture web` (a browser casts audio up; others listen)
  because a headless server usually has no audio device. To capture the host's own output instead,
  edit `/lib/systemd/system/newfoundsync.service`, change `--capture web` → `--capture system`, and
  ensure a PulseAudio/PipeWire **monitor** source is visible to the service. `DynamicUser=yes` will
  **not** see a per-user PipeWire socket — for `system` capture, run under a real login user with
  `loginctl enable-linger <user>` and a user PipeWire instance instead.
- **State dir.** The persisted self-signed TLS cert + saved port live under `/var/lib/newfoundsync`
  (the unit points `HOME` there). If the log shows a cert/settings write error, check that path.
- **Scope of the Linux port.** Build, install, and run are verified on Ubuntu 26.04 (both the default
  and `--no-default-features` configs), serving audio from a PipeWire/PulseAudio monitor plus
  web-cast relay, including **per-app** audio (a monitor capture narrowed to one application's
  stream). What is *not* in this package: local **screen capture** (it needs a desktop session with a
  portal backend, so it ships in the Flatpak — `linux-capture`) and per-*window* capture
  (Windows-only). If the build or run errors on your box, paste the output and we'll fix the
  platform gate.

## Building the AV1 encoder off Windows (`video-encode`)

Not needed for the `.deb` — it is audio + web-cast relay, and without screen capture the encoder has
nothing to feed it. `linux-capture` (the Flatpak's screen capture) implies `video-encode-source`, so
these are also the build deps for that. On Windows the encoder is always compiled; elsewhere it is
opt-in.

```bash
sudo apt-get install -y cmake nasm git g++ libclang-dev
cargo build --release -p newfoundsync --no-default-features --features video-encode-source
```

**Use `video-encode-source`, not `video-encode`.** `shiguredo_svt_av1` derives its prebuilt archive
name as `ubuntu-{VERSION_ID}` and upstream publishes only 22.04 and 24.04, so on anything newer the
download 404s:

```
Downloading prebuilt SVT-AV1 from .../libSvtAv1Enc-ubuntu-26.04_x86_64.tar.gz
curl: (22) The requested URL returned error: 404
```

`video-encode-source` compiles SVT-AV1 v4.1.0 instead. Each of those five build deps was found by
hitting its own failure, so don't trim the list: `git` for the shallow clone, `g++` because CMake
demands a C++ compiler, `libclang-dev` for bindgen. Verified on Ubuntu 26.04 — adds roughly 3 MB to
the headless binary (2.7 MB → 5.9 MB).
