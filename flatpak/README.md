# Newfoundsync — Flatpak (graphical desktop app)

Builds the **GUI** Newfoundsync server as a sandboxed Flatpak, in-runtime (so it links against the
Freedesktop runtime, not the host). The headless server is better run from the `.deb` + systemd —
see [`../crates/desktop/packaging/README-debian.md`](../crates/desktop/packaging/README-debian.md).

## Build (any Linux with flatpak + flatpak-builder)

Two manifests live here:

- **`ca.newfoundsync.Newfoundsync.screencast.yml` — what the release ships.** The GUI plus Linux
  screen capture (xdg-desktop-portal + PipeWire), the AV1 encoder (VA-API / NVENC hardware via
  FFmpeg, else SVT-AV1) and VP9: `--features linux-hw-encode,vp9-bindgen`.
- `ca.newfoundsync.Newfoundsync.yml` — an audio + web-cast-relay-only variant: no screen capture and
  no video encoder, about half the build time.

`build-bundle.sh` builds the shipped one by default and writes `~/Desktop/Newfoundsync-<version>.flatpak`.
Note that it also **installs** the result system-wide (expect a polkit prompt; the script's comments
say why). Pass the other manifest as its first argument to build the audio-only variant.

```bash
flatpak/build-bundle.sh
```

Or by hand, without installing anything:

```bash
flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo

# From the repo root — pulls the runtime/SDK/extensions, builds in-sandbox:
flatpak-builder --user --force-clean --install-deps-from=flathub \
  --repo=$HOME/nfs-flatpak-repo build-dir flatpak/ca.newfoundsync.Newfoundsync.screencast.yml

# Single-file bundle you can carry to another machine:
flatpak build-bundle $HOME/nfs-flatpak-repo ca.newfoundsync.Newfoundsync.flatpak ca.newfoundsync.Newfoundsync
```

## Install + run the bundle on another machine

```bash
flatpak install --user ca.newfoundsync.Newfoundsync.flatpak
flatpak run ca.newfoundsync.Newfoundsync
```

## Notes

- **Sandbox permissions** (`finish-args`): Wayland / X11 + `--device=dri` for the egui window,
  `--socket=pulseaudio` to capture system audio via PipeWire/Pulse, `--share=network` to serve the
  HTTPS + WebSocket to browsers on the LAN.
- The manifest builds with `--share=network` so cargo can fetch crates during the build — fine for a
  local build. A Flathub submission would instead vendor crates offline via a generated
  `cargo-sources.json` (flatpak-cargo-generator).
- Screen capture needs no extra `finish-args`: the portal's own prompt is the permission. It does
  need a desktop session with a portal backend (xdg-desktop-portal-kde / -gnome) at runtime.
