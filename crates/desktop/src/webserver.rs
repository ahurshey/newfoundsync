// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Alex Hurshman and the Newfoundsync contributors.

//! HTTP + WebSocket server (axum). Serves the embedded web client and a
//! WebSocket that hands each browser the stream config, answers NTP-style
//! clock-sync requests against the server's monotonic clock, and forwards the
//! audio/video frames published on the broadcast channels. The browser buffers,
//! syncs, and decodes — so every client plays in lock-step.
//!
//! The active stream is delivered via a `watch` channel so the GUI can swap the
//! capture source (or toggle video) live: it publishes a new [`StreamState`], the
//! old `Media`'s channels close, connected browsers see the close and reconnect,
//! and pick up the new stream automatically.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc, watch};

use newfoundsync_core::config::mono_now;

use crate::media::{Frame, Media};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
/// The calibration DSP, loaded by index.html BEFORE app.js. Part of the shell (and therefore of
/// `build_tag`) so changing the signal math rotates the tag and stale clients self-heal.
const NFS_DSP_JS: &str = include_str!("../web/nfs-dsp.js");
const SERVICE_WORKER: &str = include_str!("../web/sw.js");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");

/// The four files that make up the served shell. The name is BOTH the on-disk filename in dev mode
/// and the key for the compiled-in copy — the request URI is never used to pick or build a path, so
/// this adds no traversal surface.
#[derive(Clone, Copy)]
enum Shell {
    Index,
    AppJs,
    Dsp,
    ServiceWorker,
    Manifest,
}

impl Shell {
    const ALL: [Shell; 5] =
        [Shell::Index, Shell::AppJs, Shell::Dsp, Shell::ServiceWorker, Shell::Manifest];

    fn file_name(self) -> &'static str {
        match self {
            Shell::Index => "index.html",
            Shell::AppJs => "app.js",
            Shell::Dsp => "nfs-dsp.js",
            Shell::ServiceWorker => "sw.js",
            Shell::Manifest => "manifest.webmanifest",
        }
    }

    /// The copy compiled into this binary (`include_str!`).
    fn embedded(self) -> &'static str {
        match self {
            Shell::Index => INDEX_HTML,
            Shell::AppJs => APP_JS,
            Shell::Dsp => NFS_DSP_JS,
            Shell::ServiceWorker => SERVICE_WORKER,
            Shell::Manifest => MANIFEST,
        }
    }
}

/// Dev-only override: when `NFS_WEB_DIR` points at a directory, the shell is read from DISK per
/// request instead of from the compiled-in copies.
///
/// Why this exists: the client is embedded via `include_str!`, so a one-line JS change otherwise costs
/// a full release rebuild (~3–4 min) that on Windows additionally fails at link if the previous server
/// is still running. The client is where the bugs actually are, and it had the slowest loop in the repo.
/// With this set, a JS change is just F5.
///
/// Read once, and only honored if the directory exists — a typo'd path falls back to the embedded copies
/// rather than serving 404s.
fn dev_web_dir() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let raw = std::env::var_os("NFS_WEB_DIR")?;
        let p = std::path::PathBuf::from(raw);
        if p.is_dir() {
            tracing::warn!(
                dir = %p.display(),
                "NFS_WEB_DIR is set — serving the web client from DISK, not the embedded copy. \
                 Development only; unset it for a normal run."
            );
            Some(p)
        } else {
            tracing::error!(
                dir = %p.display(),
                "NFS_WEB_DIR is set but is not a directory — ignoring it and serving the embedded client"
            );
            None
        }
    })
    .as_deref()
}

/// This shell file's current source: from disk in dev mode, else the compiled-in copy. Falls back to
/// the embedded copy if the file is missing or unreadable, so a half-written tree can't take the
/// server down mid-edit.
fn shell_source(which: Shell) -> std::borrow::Cow<'static, str> {
    if let Some(dir) = dev_web_dir() {
        match std::fs::read_to_string(dir.join(which.file_name())) {
            Ok(s) => return std::borrow::Cow::Owned(s),
            Err(e) => tracing::warn!(
                file = which.file_name(),
                "NFS_WEB_DIR read failed ({e}); using the embedded copy for this request"
            ),
        }
    }
    std::borrow::Cow::Borrowed(which.embedded())
}

/// A content build tag — FNV-1a hash of the served shell (app.js + index.html + sw.js + manifest).
/// It changes whenever ANY of those change, so a browser running a STALE (service-worker-cached)
/// shell can detect the mismatch against `/version` and self-heal (drop the SW + caches, reload to
/// fresh code). sw.js and the manifest are folded in so a change touching only one of them still
/// rotates the tag/bucket and triggers the client's `<head>` self-heal.
///
/// Computed once normally. In `NFS_WEB_DIR` mode it is recomputed from the CURRENT on-disk bytes on
/// every call — otherwise the tag baked into the page you just reloaded wouldn't match `/version`, and
/// the client's watchdog would decide the shell was stale and heal in a loop.
fn build_tag() -> std::borrow::Cow<'static, str> {
    fn compute() -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
        for which in Shell::ALL {
            for &b in shell_source(which).as_bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV-1a prime
            }
        }
        format!("{h:016x}")
    }
    if dev_web_dir().is_some() {
        return std::borrow::Cow::Owned(compute());
    }
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    std::borrow::Cow::Borrowed(TAG.get_or_init(compute).as_str())
}

/// The RELEASE version (`0.1.3`), as shown in the client's footer so a bug report can name the build.
///
/// Deliberately NOT `build_tag()`, which is a content hash of the web shell used for cache-busting and
/// is blind to Rust-side changes. This is the crate version, which is what a tag corresponds to.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A shell file with its placeholders stamped: `__NFS_BUILD__` with the current build tag (what the
/// client-side self-heal check compares against) and `__NFS_VERSION__` with the release version (what
/// the footer displays). Cached in normal operation; re-read + re-stamped per request under
/// `NFS_WEB_DIR`.
fn shell_body(which: Shell) -> std::borrow::Cow<'static, str> {
    if dev_web_dir().is_some() {
        let tag = build_tag();
        return std::borrow::Cow::Owned(
            shell_source(which)
                .replace("__NFS_BUILD__", &tag)
                .replace("__NFS_VERSION__", APP_VERSION),
        );
    }
    // Normal path: substitute once, then hand out a borrow forever.
    macro_rules! once {
        ($slot:ident) => {{
            static $slot: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            std::borrow::Cow::Borrowed(
                $slot
                    .get_or_init(|| {
                        which
                            .embedded()
                            .replace("__NFS_BUILD__", &build_tag())
                            .replace("__NFS_VERSION__", APP_VERSION)
                    })
                    .as_str(),
            )
        }};
    }
    match which {
        Shell::Index => once!(INDEX_S),
        Shell::AppJs => once!(APP_S),
        Shell::Dsp => once!(DSP_S),
        Shell::ServiceWorker => once!(SW_S),
        Shell::Manifest => once!(MANIFEST_S),
    }
}

fn index_body() -> std::borrow::Cow<'static, str> {
    shell_body(Shell::Index)
}
fn app_js_body() -> std::borrow::Cow<'static, str> {
    shell_body(Shell::AppJs)
}
fn nfs_dsp_body() -> std::borrow::Cow<'static, str> {
    shell_body(Shell::Dsp)
}
/// The service worker. Goes through the same stamping path as the other shell files for uniformity,
/// but note that `sw.js` no longer *contains* `__NFS_BUILD__` — it is a self-destruct stub that caches
/// nothing (it unregisters itself and clears any leftover caches), so there is no cache name left to
/// rotate. It stays folded into `build_tag()` so that changing the stub still rotates the tag.
fn service_worker_body() -> std::borrow::Cow<'static, str> {
    shell_body(Shell::ServiceWorker)
}
fn manifest_body() -> std::borrow::Cow<'static, str> {
    shell_body(Shell::Manifest)
}
// Branding (the Newfoundland badge) — shared with the exe/GUI icon.
const FAVICON_PNG: &[u8] = include_bytes!("../../../branding/icon-32.png");
const ICON_128_PNG: &[u8] = include_bytes!("../../../branding/icon-128.png");
const ICON_256_PNG: &[u8] = include_bytes!("../../../branding/icon-256.png");
const ICON_512_PNG: &[u8] = include_bytes!("../../../branding/icon-512.png");
const ICON_512_MASKABLE_PNG: &[u8] = include_bytes!("../../../branding/icon-512-maskable.png");

/// Client→server: NTP-style clock request (first byte).
const MSG_CLOCK_REQ: u8 = 0x10;
/// Server→client: clock reply, then the server's monotonic ns (i64 BE).
const MSG_CLOCK_RSP: u8 = 0x11;

/// Server→client: set this client's server-controlled ("remote") volume.
/// Payload after the tag byte: an `f32` (little-endian) gain multiplier (≥ 0).
const MSG_SET_VOLUME: u8 = 0x20;
/// Client→server: HELLO — identify with a stable id (persists across reconnects,
/// from the browser's `localStorage`) plus a friendly display name.
/// Payload: `[id_len: u8][stable_id utf8][name utf8 …]`.
const MSG_HELLO: u8 = 0x21;
/// Server↔client calibration orchestration (Phase B: "Calibrate all"). The byte after the tag
/// is a sub-type: server→client ROLE (1) assigns reference/follower + code seeds + TDMA slot;
/// client→server STATUS (2) carries a short UTF-8 progress string for the GUI.
const MSG_CALIB_CTRL: u8 = 0x22;
const CALIB_SUB_ROLE: u8 = 1; // server→client: [0x22][1][role:u8][refSeed u32 LE][selfSeed u32 LE][slot u8]
const CALIB_SUB_STATUS: u8 = 2; // client→server: [0x22][2][utf8 status text]
/// Role byte in a ROLE message. 0 = idle/stop, 1 = reference (emit), 2 = follower (listen+align).
const CALIB_ROLE_IDLE: u8 = 0;
/// Server→client: set this client's server-controlled sync offset (a playout nudge
/// that ADDS to the device's own trim). Payload after the tag: an `i32` (LE) of
/// milliseconds — positive = play later, negative = earlier.
const MSG_SET_TRIM: u8 = 0x23;

/// Client→server: the client reports its *actual* effective sync offset (its own local
/// trim from calibration/its slider PLUS our [`MSG_SET_TRIM`] offset). Payload after the
/// tag: an `i32` (LE) of milliseconds. Lets the GUI show each device's real sync instead
/// of only the value the server commanded (which is 0 until the operator touches it).
const MSG_CLIENT_SYNC: u8 = 0x24;

/// Server→client: what the SOURCE is doing right now, `[0x26][flags: u8]`.
///
/// A client cannot work this out for itself. Frames keep arriving through digital silence, so a
/// paused player looks exactly like music; and "no frames" looks the same whether the source died
/// or nobody has pressed Cast yet. The server knows both (the capture level, and the cast slot), so
/// it says — and the client can show "nothing is playing" or "waiting for a cast" instead of
/// "playing" over silence or "no audio" over a perfectly healthy idle relay.
const MSG_STREAM_INFO: u8 = 0x26;
/// Client→server: the Android TV app page's report on the TV it runs on, `[0x27][utf8 JSON]` (browser
/// version, whether sound started without a tap, output latency). Logged and kept on the client's
/// [`ClientEntry::tv_report`].
const MSG_TV_REPORT: u8 = 0x27;
/// The largest TV report kept. It is a handful of short fields.
const MAX_TV_REPORT_BYTES: usize = 2048;
/// The source is being captured and is carrying only digital silence.
const INFO_SILENT: u8 = 1;
/// The source is a web cast and no client holds the cast slot.
const INFO_AWAITING_CAST: u8 = 2;
/// How many consecutive one-second checks of silence before a client is told. Long enough that the
/// gap between two songs is not announced as "nothing is playing".
const SILENT_AFTER_TICKS: u32 = 5;

/// The [`MSG_STREAM_INFO`] flags for a stream.
fn stream_info_flags(is_cast: bool, cast_held: bool, stalled: bool, silent_ticks: u32) -> u8 {
    if is_cast {
        // A relayed cast is never decoded here, so there is no level to call silent.
        return if cast_held { 0 } else { INFO_AWAITING_CAST };
    }
    // A stalled pipeline is not "silent", it is broken — and the client's own stall detection
    // already reports that, more precisely than a flag sent over the same failing path could.
    if !stalled && silent_ticks >= SILENT_AFTER_TICKS {
        INFO_SILENT
    } else {
        0
    }
}

/// Server→client: reset this client's OWN sync trim to 0 and clear its "aligned" state. No payload.
///
/// Distinct from [`MSG_SET_TRIM`] 0, which only clears the SERVER's offset — the device's own
/// calibration trim is local state the server cannot otherwise reach, and it is where a calibrated
/// device keeps its whole speaker-output-latency compensation. Resetting sync from the GUI means
/// both: this message, plus the server's own offset going to 0.
const MSG_RESET_SYNC: u8 = 0x25;

// --- Web-client cast (uplink relay) — only meaningful when the active source is WebUplink. ---
/// C→S: a casting client's Opus packet. `[0x30][opus bytes]` (server stamps PTS, re-broadcasts).
const MSG_UP_AUDIO: u8 = 0x30;
/// C→S: a casting client's H.264 access unit. `[0x31][key u8][Annex-B bytes]` (Phase 2).
const MSG_UP_VIDEO: u8 = 0x31;
/// C→S: claim the single caster slot. `[0x32]`.
const MSG_CAST_REQUEST: u8 = 0x32;
/// S→C: grant/deny + the server's encode targets the caster must use. Fixed 21-byte layout:
/// `[0x33][grant u8][videoOn u8][w u16 LE][h u16 LE][fps u8][vKbps u32 LE][aBps u32 LE][sampleRate u32 LE][channels u8]`.
const MSG_CAST_GRANT: u8 = 0x33;
/// C↔S: stop casting (caster requests, or operator stops it via the clients panel). `[0x34]`.
const MSG_CAST_STOP: u8 = 0x34;

// --- Cast / uplink safety limits ----------------------------------------------------------------
/// Bounded per-client outbound queues, drained by a dedicated write task so a slow reader can never
/// block the serve() loop (which must stay live to free the caster slot + registry entry on drop).
///
/// Two queues, drained with priority. Everything small and timing-critical — config, control, clock
/// replies and AUDIO — goes on `OUT_QUEUE`; video on `VIDEO_QUEUE`. With one shared 256-slot queue a
/// video keyframe burst or a brief Wi-Fi stall filled it in ~2.5 s (less than the client's 3 s buffer)
/// and then dropped audio as readily as video; every dropped audio frame is a hole the client has to
/// heal. Video is the one to shed: a dropped video frame costs a stutter, a dropped audio frame costs
/// sync. 512 slots is ~10 s of 20 ms audio frames (~1 MB at 510 kbps), covering the deepest sane buffer.
const OUT_QUEUE: usize = 512;
const VIDEO_QUEUE: usize = 256;
/// Per-socket write deadline: a wedged / half-open peer is evicted within this, not held forever.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Max caster uplink payload (AFTER the tag byte). Opus stays well under 8 KiB even at 510 kbps; 4 MiB
/// covers a pathological H.264 keyframe while staying under the WS frame cap.
const MAX_UP_AUDIO_BYTES: usize = 8 * 1024;
const MAX_UP_VIDEO_BYTES: usize = 4 * 1024 * 1024;
/// How long the single caster slot may be held without any uplink frame arriving before it is
/// reclaimed. A peer that vanishes without a FIN (phone sleeps, Wi-Fi drops, tab frozen) leaves its
/// TCP connection open from our side, so `ClientGuard` never runs and the slot stays claimed —
/// blocking every other device from casting with no way to clear it short of restarting the server.
/// Generous enough that a genuine caster mid-silence is never evicted: even a muted cast keeps sending
/// Opus frames every 20 ms.
const CAST_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Floor for the per-connection caster upload budget (covers audio-only casts + overhead). The ACTUAL
/// budget is derived per-connection from the server-dictated bitrate in serve() (see uplink_rate_exceeded),
/// so no operator quality preset — up to the 80 Mbps video clamp — can false-trip the limiter.
const UPLINK_MIN_BUDGET_BYTES: usize = 2 * 1024 * 1024;

/// The connection id of the single active caster (web-uplink source), or `None`. Shared between
/// the GUI (operator "Stop cast") and the per-client serve() tasks (claim/relay/release).
pub type CastState = Arc<Mutex<Option<u64>>>;

/// The currently-served stream. Swapped atomically via the `watch` channel when
/// the source changes.
#[derive(Clone)]
pub struct StreamState {
    pub config_json: String,
    /// The codec of the frames on `audio_tx` (`"opus"` or `"pcm"`). A TV page that cannot decode Opus
    /// itself asks for PCM, and this says whether its frames need decoding first.
    pub audio_codec: &'static str,
    pub audio_tx: broadcast::Sender<Frame>,
    pub video_tx: broadcast::Sender<Frame>,
    /// Present iff the active source is a web-client cast: the relay the serve() task pushes a
    /// caster's uploaded frames into. `Some` also signals to serve() that casting is allowed.
    pub cast_relay: Option<Arc<crate::media::CastRelay>>,
    /// This stream's liveness/failure counters, reported by `/health`. Rides on the stream (rather
    /// than `AppState`) so a source swap automatically publishes the NEW pipeline's counters.
    pub health: Arc<crate::media::MediaHealth>,
    /// The playout buffer every client was told to use (config `bufferMs`). A media frame still queued
    /// for a client this long after its PTS can no longer be played on time, so the write task drops it.
    pub buffer_ms: i64,
}

impl StreamState {
    pub fn from_media(media: &Media) -> StreamState {
        StreamState {
            config_json: media.config.to_json(),
            audio_codec: media.config.audio_codec,
            audio_tx: media.audio_tx.clone(),
            video_tx: media.video_tx.clone(),
            cast_relay: media.cast_relay.clone(),
            health: media.health.clone(),
            buffer_ms: media.config.buffer_ms,
        }
    }
}

/// A connected web client the server can address individually — for per-client
/// volume today, calibration orchestration (Phase B) later. Lives in a
/// [`ClientRegistry`] keyed by the ephemeral connection id.
pub struct ClientEntry {
    /// Ephemeral per-connection id (the registry key); a fresh one each connect.
    pub conn_id: u64,
    /// Stable id the browser persists in `localStorage` and sends in HELLO. Lets
    /// the GUI keep a client's volume across reconnects. Empty until HELLO arrives.
    pub stable_id: String,
    /// Friendly display name from HELLO. Empty until HELLO arrives.
    pub name: String,
    /// Push channel: bytes queued here are delivered to this client as a binary WS
    /// message by its `serve()` task (e.g. a [`MSG_SET_VOLUME`] frame from the GUI).
    pub ctrl_tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Last effective remote volume pushed to this client (perClient × master).
    pub volume: f32,
    /// Last server-controlled sync offset (ms) pushed to this client.
    pub trim_ms: i32,
    /// The client's *actual* effective sync offset (ms), as it last reported via
    /// [`MSG_CLIENT_SYNC`] — its own local trim (calibration / its slider) plus our pushed
    /// offset. `None` until the first report. The GUI shows this so calibrated devices read
    /// their real, differing offsets instead of the commanded 0.
    pub reported_trim_ms: Option<i32>,
    /// Latest calibration progress this client reported (CALIB_CTRL STATUS), for the GUI.
    pub calib_status: String,
    /// True once HELLO has been received (so `stable_id`/`name` are meaningful).
    pub identified: bool,
    /// The [`MSG_STREAM_INFO`] flags last sent to this client; `None` until the first send, so a
    /// newly connected client is always told the current state.
    pub stream_info: Option<u8>,
    /// Frames this client never received: shed because its outbound queue was full, plus frames the
    /// broadcast ring overwrote before this task could read them (tokio reports the latter count and
    /// it used to be discarded). Non-zero is the objective signal that stuttering is THIS client
    /// falling behind — not the network, and not the browser's decoder.
    pub frames_dropped: Arc<AtomicU64>,
    /// True for the Android TV app's sound-only page (`/tv`, plain HTTP): it has no WebCodecs, so the
    /// server sends it PCM and no video.
    pub pcm: bool,
    /// What a TV app page reported about the TV it runs on ([`MSG_TV_REPORT`]). Empty until it reports.
    pub tv_report: String,
}

/// All currently-connected clients, keyed by ephemeral connection id. Shared
/// between the web server (insert on connect, remove on drop, fill in on HELLO)
/// and the GUI (render the list + push per-client volume via each `ctrl_tx`).
pub type ClientRegistry = Arc<Mutex<HashMap<u64, ClientEntry>>>;

/// Build a server→client [`MSG_SET_VOLUME`] frame carrying `gain` (f32 LE).
/// Exposed so the GUI can push volume without re-encoding the wire format.
pub fn set_volume_msg(gain: f32) -> Vec<u8> {
    let mut m = Vec::with_capacity(5);
    m.push(MSG_SET_VOLUME);
    m.extend_from_slice(&gain.to_le_bytes());
    m
}

/// Build a server→client [`MSG_SET_TRIM`] frame carrying `ms` (i32 LE).
/// Exposed so the GUI can push per-client sync without re-encoding the wire format.
pub fn set_trim_msg(ms: i32) -> Vec<u8> {
    let mut m = Vec::with_capacity(5);
    m.push(MSG_SET_TRIM);
    m.extend_from_slice(&ms.to_le_bytes());
    m
}

/// Build a server→client [`MSG_RESET_SYNC`] frame (tag only, no payload).
/// Exposed so the GUI's per-client and "Reset all" buttons can clear a device's own trim.
pub fn reset_sync_msg() -> Vec<u8> {
    vec![MSG_RESET_SYNC]
}

/// Build a server→client [`MSG_CAST_GRANT`]. On grant, carries the server's encode targets the
/// caster must use (so all receivers get the operator's quality). Fixed 21-byte layout; on deny,
/// the param bytes are zero. `relay` supplies the targets when granting.
fn cast_grant_msg(grant: bool, relay: Option<&crate::media::CastRelay>) -> Vec<u8> {
    let mut m = Vec::with_capacity(21);
    m.push(MSG_CAST_GRANT);
    m.push(grant as u8);
    match relay {
        Some(r) if grant => {
            m.push(r.video_on as u8);
            m.extend_from_slice(&r.width.to_le_bytes());
            m.extend_from_slice(&r.height.to_le_bytes());
            m.push(r.fps);
            m.extend_from_slice(&r.video_kbps.to_le_bytes());
            m.extend_from_slice(&r.audio_bps.to_le_bytes());
            m.extend_from_slice(&r.sample_rate.to_le_bytes());
            m.push(r.channels);
        }
        _ => m.extend_from_slice(&[0u8; 19]), // denied: pad to the fixed length
    }
    m
}

/// Build a [`MSG_CAST_STOP`] frame (operator stops the active cast). Exposed for the GUI.
pub fn cast_stop_msg() -> Vec<u8> {
    vec![MSG_CAST_STOP]
}

/// Build a CALIB_CTRL ROLE frame: assign this client a calibration role + code seeds + TDMA slot.
/// `role`: 0 = idle/stop, 1 = reference, 2 = follower. Exposed for the GUI's "Calibrate all".
pub fn calib_role_msg(role: u8, ref_seed: u32, self_seed: u32, slot: u8) -> Vec<u8> {
    let mut m = Vec::with_capacity(12);
    m.push(MSG_CALIB_CTRL);
    m.push(CALIB_SUB_ROLE);
    m.push(role);
    m.extend_from_slice(&ref_seed.to_le_bytes());
    m.extend_from_slice(&self_seed.to_le_bytes());
    m.push(slot);
    m
}

/// Build a CALIB_CTRL "stop" frame (ROLE = idle) to abort calibration on a client.
pub fn calib_stop_msg() -> Vec<u8> {
    calib_role_msg(CALIB_ROLE_IDLE, 0, 0, 0)
}

/// Longest device name kept from a HELLO, in characters (matches what settings persists).
const MAX_CLIENT_NAME_CHARS: usize = 64;
/// Longest calibration status line kept from a client, in characters.
const MAX_CALIB_STATUS_CHARS: usize = 256;

/// Decode client-supplied text for display: lossy UTF-8, control characters dropped, at most
/// `max_chars` characters. Only a prefix of the bytes is decoded, so an 8 MiB message costs nothing.
/// The GUI lays these strings out every frame and `/status` embeds them, so they must stay small.
fn client_text(bytes: &[u8], max_chars: usize) -> String {
    let prefix = &bytes[..bytes.len().min(max_chars * 4)]; // a char is at most 4 UTF-8 bytes
    String::from_utf8_lossy(prefix).chars().filter(|c| !c.is_control()).take(max_chars).collect()
}

/// Parse a HELLO payload `[0x21][id_len: u8][stable_id][name …]` → (stable_id, name).
/// Returns `None` if it's too short to hold the declared id, or the id is not a plain short token
/// ([`crate::settings::device_id_ok`]) — such a client stays anonymous and is never remembered.
fn parse_hello(b: &[u8]) -> Option<(String, String)> {
    if b.len() < 2 {
        return None;
    }
    let id_len = b[1] as usize;
    if b.len() < 2 + id_len {
        return None;
    }
    let stable_id = std::str::from_utf8(&b[2..2 + id_len]).ok()?;
    if !crate::settings::device_id_ok(stable_id) {
        return None;
    }
    let name = client_text(&b[2 + id_len..], MAX_CLIENT_NAME_CHARS);
    Some((stable_id.to_owned(), name))
}

struct AppState {
    stream: watch::Receiver<Arc<StreamState>>,
    clients: Arc<AtomicUsize>,
    clients_reg: ClientRegistry,
    next_id: AtomicU64,
    /// The single active caster's conn_id (web-uplink source), or None. Shared with the GUI.
    cast: CastState,
    /// The HTTPS port and the SHA-256 of its certificate (lower-case hex, of the DER), both `None`
    /// when serving plain HTTP. `/hello` reports them so the Android TV app can load the HTTPS page
    /// (the one with WebCodecs, so video) and accept this server's self-signed certificate, and only
    /// this one.
    https_port: Option<u16>,
    cert_sha256: Option<String>,
}

/// The plain-HTTP port next to the HTTPS one (HTTPS port + 1, 47001 by default). The Android TV app
/// finds servers on it (`/hello`, no certificate to deal with while searching) and falls back to its
/// sound-only page there (`/tv`) if the HTTPS page will not load.
pub fn tv_port(https_port: u16) -> u16 {
    https_port.checked_add(1).unwrap_or(https_port - 1)
}

/// Run the web server until shutdown. `stream` carries the active capture/stream
/// (swappable live); `clients` tracks the number of connected browsers. When
/// `use_tls` is true (the default) it serves HTTPS so browsers grant a secure
/// context (required for WebCodecs); plain HTTP is only for localhost/reverse-proxy.
pub async fn run(
    stream: watch::Receiver<Arc<StreamState>>,
    clients: Arc<AtomicUsize>,
    clients_reg: ClientRegistry,
    cast: CastState,
    addr: SocketAddr,
    use_tls: bool,
    tv_addr: Option<SocketAddr>,
) -> Result<()> {
    let _ = STARTED_AT.set(std::time::Instant::now()); // for /health uptime
    let tls_pem = if use_tls {
        // Two crypto providers are compiled in (ring + aws-lc); pick one as the process
        // default before axum-server builds its ServerConfig.
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(crate::tls::load_or_create_cert().context("TLS certificate")?)
    } else {
        None
    };
    let cert_sha256 = tls_pem.as_ref().and_then(|(cert, _)| cert_fingerprint(cert));
    let state = Arc::new(AppState {
        stream,
        clients,
        clients_reg,
        next_id: AtomicU64::new(1),
        cast,
        https_port: use_tls.then_some(addr.port()),
        cert_sha256,
    });

    spawn_stall_watchdog(state.clone());

    let app = Router::new()
        .route("/", get(index))
        .route("/status", get(status)) // headless-friendly live view of connected clients
        .route("/app.js", get(app_js))
        .route("/nfs-dsp.js", get(nfs_dsp)) // calibration DSP; index.html loads it before app.js
        .route("/version", get(version)) // content build tag — the client self-heals a stale cached shell
        .route("/health", get(health)) // build identity + pipeline liveness (JSON, for diagnosis)
        .route("/sw.js", get(service_worker))
        .route("/manifest.webmanifest", get(manifest))
        .route("/favicon.png", get(favicon_png))
        .route("/icon-128.png", get(icon_128_png))
        .route("/icon-256.png", get(icon_256_png))
        .route("/icon-512.png", get(icon_512_png))
        .route("/icon-512-maskable.png", get(icon_512_maskable_png))
        .route("/ws", get(ws_upgrade))
        .route("/tv", get(tv_sound_page)) // the Android TV app's sound-only fallback (plain HTTP)
        .route("/hello", get(hello)) // "is this a Newfoundsync server?" — for the Android TV app's search
        .with_state(state);

    // The TV app's plain-HTTP port. Its failure to bind is logged, not fatal: everything else still
    // works, only the Android TV app cannot find this server.
    if let Some(tv_addr) = tv_addr.filter(|a| a.port() != addr.port()) {
        let app = app.clone();
        tokio::spawn(async move {
            match tokio::net::TcpListener::bind(tv_addr).await {
                Ok(listener) => {
                    tracing::info!(addr = %tv_addr, "Android TV app port listening (plain HTTP)");
                    if let Err(e) = axum::serve(listener, app.into_make_service()).await {
                        tracing::error!("Android TV app port stopped: {e:#}");
                    }
                }
                Err(e) => tracing::warn!(
                    addr = %tv_addr,
                    "could not open the Android TV app's port ({e}); the TV app will not find this \
                     server until it is free"
                ),
            }
        });
    }

    let Some((cert_pem, key_pem)) = tls_pem else {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind HTTP server on {addr}"))?;
        tracing::warn!(%addr, build = crate::BUILD_ID, "serving plain HTTP — WebCodecs only works via localhost or a TLS proxy");
        axum::serve(listener, app.into_make_service()).await.context("web server error")?;
        return Ok(());
    };

    let config = RustlsConfig::from_pem(cert_pem, key_pem).await.context("load TLS config")?;

    tracing::info!(
        %addr,
        build = crate::BUILD_ID,
        "HTTPS server listening — open https://<this-pc>:{} (accept the one-time self-signed cert)",
        addr.port()
    );
    axum_server::bind_rustls(addr, config)
        .serve(app.into_make_service())
        .await
        .context("web server error")?;
    Ok(())
}

async fn index(RawQuery(query): RawQuery) -> axum::response::Response {
    if let Some((id, name)) = tv_app_params(query.as_deref()) {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            tv_app_page_body(&index_body(), &id, &name),
        )
            .into_response();
    }
    // no-cache so a rebuilt shell is never masked by browser/proxy heuristic caching
    // (the service worker is network-first, but the very first load predates it).
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
        index_body(),
    )
        .into_response()
}

/// The Android TV app's sound-only page (`/tv?app=1&id=…&name=…`, plain HTTP): the same page and the
/// same `app.js`, hands-free (starts by itself, no controls, named by the app), taking PCM because a
/// plain-HTTP page has no WebCodecs. The app uses it only when the HTTPS page will not load.
fn tv_sound_page_body(index: &str, app: Option<(&str, &str)>) -> String {
    let app_js = match app {
        Some((id, name)) => format!(
            " window.NFS_APP = {{\"id\":{},\"name\":{}}};",
            script_safe(&json_str(id)),
            script_safe(&json_str(name))
        ),
        None => String::new(),
    };
    index.replacen("<html lang=\"en\">", "<html lang=\"en\" class=\"handsfree\">", 1).replacen(
        "<head>",
        &format!("<head>\n<script>window.NFS_PCM = true;{app_js}</script>"),
        1,
    )
}

/// The main page as the Android TV app opens it over HTTPS (`/?app=1&id=…&name=…`): hands-free (starts
/// by itself, no controls, named by the app) and decoding with WebCodecs, so video plays too, full
/// screen.
fn tv_app_page_body(index: &str, id: &str, name: &str) -> String {
    let head = format!(
        "<head>\n<script>window.NFS_TV = {{\"id\":{},\"name\":{}}};</script>",
        script_safe(&json_str(id)),
        script_safe(&json_str(name))
    );
    index
        .replacen("<html lang=\"en\">", "<html lang=\"en\" class=\"handsfree tv\">", 1)
        .replacen("<head>", &head, 1)
}

/// A JSON literal made safe to sit inside an inline `<script>`: a `<` can never start `</script>`.
fn script_safe(json: &str) -> String {
    json.replace('<', "\\u003c")
}

/// The `app`, `id` and `name` query parameters of an Android TV app's request, if it is one. The id
/// must be a plain token a settings key accepts, and the name is cut to 64 characters.
fn tv_app_params(query: Option<&str>) -> Option<(String, String)> {
    let q = query?;
    let mut app = false;
    let (mut id, mut name) = (None, None);
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "app" => app = v == "1",
            "id" => id = Some(percent_decode(v)),
            "name" => name = Some(percent_decode(v)),
            _ => {}
        }
    }
    let id = id.filter(|i| app && crate::settings::device_id_ok(i))?;
    let name: String =
        name.unwrap_or_default().chars().filter(|c| !c.is_control()).take(64).collect();
    let name = if name.trim().is_empty() { "Android TV".to_string() } else { name };
    Some((id, name))
}

/// `application/x-www-form-urlencoded` decoding (`+` is a space, `%XX` a byte), lossy on bad UTF-8.
fn percent_decode(s: &str) -> String {
    fn hex(c: u8) -> Option<u8> {
        (c as char).to_digit(16).map(|d| d as u8)
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn tv_sound_page(RawQuery(query): RawQuery) -> impl IntoResponse {
    let app = tv_app_params(query.as_deref());
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
        tv_sound_page_body(&index_body(), app.as_ref().map(|(i, n)| (i.as_str(), n.as_str()))),
    )
}

/// `{"app":"newfoundsync","name":"Office PC","version":"0.1.4"}` — how the Android TV app recognises
/// a Newfoundsync server among whatever else answers on the port while it searches the network.
async fn hello(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = state.stream.borrow().config_json.clone();
    let name = serde_json::from_str::<serde_json::Value>(&config)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default();
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        format!(
            "{{\"app\":\"newfoundsync\",\"name\":{},\"version\":{},\"httpsPort\":{},\"certSha256\":{}}}",
            json_str(&name),
            json_str(APP_VERSION),
            state.https_port.map(|p| p.to_string()).unwrap_or_else(|| "null".into()),
            state.cert_sha256.as_deref().map(json_str).unwrap_or_else(|| "null".into()),
        ),
    )
}

/// SHA-256 of the first certificate in `pem`, as lower-case hex: what Android's `SslCertificate`
/// hashes to when the TV app checks it is talking to this server.
fn cert_fingerprint(pem: &[u8]) -> Option<String> {
    use rustls::pki_types::pem::PemObject;
    let der = rustls::pki_types::CertificateDer::from_pem_slice(pem).ok()?;
    let digest = ring::digest::digest(&ring::digest::SHA256, der.as_ref());
    Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// `s` as a JSON string literal.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

async fn app_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        app_js_body(),
    )
}

async fn nfs_dsp() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        nfs_dsp_body(),
    )
}

/// The current content build tag (plain text). The client fetches this on load and, if it differs
/// from the tag stamped into the running app.js/index.html, drops the SW + caches and reloads.
async fn version() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
        build_tag(),
    )
}

/// Process start, so `/health` can report uptime.
static STARTED_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// How long without a published frame counts as a stall. Audio frames arrive every 20 ms, so 2 s of
/// nothing is unambiguous while still tolerating a scheduling hiccup.
pub const STALL_MS: i64 = 2_000;

/// Watch the pipeline and SAY SOMETHING when it stops producing.
///
/// Without this, capture or encode can die and every indicator keeps reading normal — the GUI pill, the
/// client count, `/status`, and each browser's "playing" state — so the first sign of trouble is a room
/// full of people noticing the silence. Headless has no pill at all, which makes the log the only
/// channel. Logs the transition in BOTH directions (once each, not per tick) so the log shows a
/// bounded outage rather than a wall of repeats.
fn spawn_stall_watchdog(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut audio_bad = false;
        let mut video_bad = false;
        // Which stream's capture-closed we already logged (its health allocation, as an address).
        let mut capture_closed_logged: usize = 0;
        // Consecutive ticks the current stream's capture level has read zero, and which stream that
        // count belongs to (a source swap starts the count again).
        let mut silent_ticks: u32 = 0;
        let mut silent_stream: usize = 0;
        loop {
            tick.tick().await;
            // Clone out immediately — never hold a watch borrow across an await.
            let s = state.stream.borrow().clone();
            let h = &s.health;

            // ---- AUDIO ------------------------------------------------------------------------
            let stalled = audio_stall_is_a_fault(&state, &s);
            if stalled && !audio_bad {
                audio_bad = true;
                tracing::error!(
                    stalled_ms = h.audio_stall_ms().unwrap_or(-1),
                    clients = state.clients.load(Ordering::Relaxed),
                    "AUDIO HAS STOPPED — the pipeline was producing and is now silent; connected \
                     clients will hear nothing"
                );
            } else if !stalled && audio_bad {
                audio_bad = false;
                // Only claim recovery when audio is genuinely FLOWING again. Previously any
                // not-stalled state cleared the latch, so a source swap (fresh zeroed counters) or a
                // cast simply ending logged "recovered" about something that had not recovered.
                let flowing = h.audio_stall_ms().map(|ms| ms <= STALL_MS).unwrap_or(false);
                if flowing {
                    tracing::info!("audio recovered — frames are flowing again");
                } else {
                    tracing::info!(
                        "audio stall cleared — this stream is no longer expected to produce audio"
                    );
                }
            }

            // ---- TELL THE CLIENTS WHAT THE SOURCE IS DOING ------------------------------------
            // See MSG_STREAM_INFO. Sent to a client only when it differs from what that client was
            // last told, so this costs nothing on a steady stream.
            {
                let stream_id = Arc::as_ptr(h) as usize;
                if silent_stream != stream_id {
                    silent_stream = stream_id;
                    silent_ticks = 0;
                }
                let producing = h.audio_stall_ms().is_some();
                silent_ticks = if producing && h.level() == [0.0, 0.0] {
                    silent_ticks.saturating_add(1)
                } else {
                    0
                };
                let cast_held = state.cast.lock().map(|c| c.is_some()).unwrap_or(false);
                let flags =
                    stream_info_flags(s.cast_relay.is_some(), cast_held, stalled, silent_ticks);
                if let Ok(mut reg) = state.clients_reg.lock() {
                    for e in reg.values_mut() {
                        if e.stream_info != Some(flags)
                            && e.ctrl_tx.send(vec![MSG_STREAM_INFO, flags]).is_ok()
                        {
                            e.stream_info = Some(flags);
                        }
                    }
                }
            }

            // ---- VIDEO ------------------------------------------------------------------------
            // Total video death, which the first version of this watchdog missed entirely: it only
            // ever used video freshness as a GATE for the capture check, so the worse failure — video
            // stopping altogether — was the one case never reported. Gated on `video_expected` so a
            // stream with video switched off is silent, not "broken".
            let video_stalled = h.video_expected.load(Ordering::Relaxed)
                && h.video_stall_ms().map(|ms| ms > STALL_MS).unwrap_or(false);
            if video_stalled && !video_bad {
                video_bad = true;
                tracing::error!(
                    stalled_ms = h.video_stall_ms().unwrap_or(-1),
                    "VIDEO HAS STOPPED — the encoder was producing and has stopped; clients will see \
                     a frozen picture"
                );
            } else if !video_stalled && video_bad {
                video_bad = false;
                tracing::info!("video recovered — frames are flowing again");
            }

            // ---- SCREEN CAPTURE --------------------------------------------------------------
            // Reported ONLY from the authoritative signal (Windows closed the session), never from
            // frame silence. WGC delivery is change-driven: a static screen produces no frames for an
            // unbounded time, so a silence heuristic fires on a still slide — the most ordinary state
            // a screen-share has.
            //
            // Logged once PER STREAM, and the flag is left set. It used to be cleared here with a
            // `swap(false)`, but the capture loop mirrors its own closed latch back into this flag on
            // every tick — so the swap bought one second of quiet, the line repeated every second for
            // as long as the stream lived, and `/health`, `/status` and the server window (which only
            // peek) could each miss it in the gap.
            let stream_id = Arc::as_ptr(h) as usize;
            if h.capture_closed.load(Ordering::Relaxed) && capture_closed_logged != stream_id {
                capture_closed_logged = stream_id;
                tracing::error!(
                    "SCREEN CAPTURE SESSION CLOSED — the shared window or display is gone (or access \
                     was revoked). Video is now frozen on the last captured frame; re-pick the source."
                );
            }
        }
    });
}

/// Whether stale audio should be reported as a FAULT for the current stream.
///
/// The subtlety that made the first version cry wolf: for a web-uplink source the casting client is the
/// ONLY audio producer, so "no audio" is the normal state whenever nobody holds the cast slot — between
/// casts, after a caster stops, after an idle reclaim. The timestamp from the last cast stays behind, so
/// a naive age check reports a permanent fault on any server that has ever hosted a cast. Gating on the
/// slot keeps the alert that matters (a caster that died while still holding the slot) and drops the one
/// that doesn't.
///
/// Shared by the watchdog, `/health` and `/status` deliberately — three copies of this predicate would
/// drift and disagree with each other.
fn audio_stall_is_a_fault(state: &AppState, s: &StreamState) -> bool {
    audio_stalled(s, state.cast.lock().map(|c| c.is_some()).unwrap_or(false))
}

/// The predicate itself, free of `AppState` so the server window can ask the same question with the
/// same answer: the window's status must never disagree with the log, `/health` and `/status`.
/// `cast_held` is whether a client currently holds the cast slot.
pub fn audio_stalled(s: &StreamState, cast_held: bool) -> bool {
    if !s.health.audio_stall_ms().map(|ms| ms > STALL_MS).unwrap_or(false) {
        return false; // fresh, or never produced (= waiting, not a fault)
    }
    if s.cast_relay.is_some() {
        // Web uplink: only a currently-held cast slot can stall.
        return cast_held;
    }
    true // local capture should always be producing
}

/// Build identity + pipeline liveness as JSON. Answers the two questions that a field report can't
/// currently answer: *which build is this box running* (hand-copied .exe files are otherwise
/// indistinguishable — `/version` only hashes the web shell and is blind to Rust changes), and *is the
/// pipeline actually producing media* (frame counters + the age of the last frame, so silence-with-no-
/// error is visible without standing in front of a speaker).
async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let s = state.stream.borrow().clone();
    let h = &s.health;
    let now = mono_now();
    // Age of the last published frame, in ms; -1 (and ONLY -1) means "none produced yet".
    // `.max(0)` because a negative age is meaningless here and, worse, could land on the -1 sentinel
    // and claim a live stream had never produced a frame.
    let age_ms = |last: i64| -> i64 {
        if last == 0 {
            -1
        } else {
            ((now - last).max(0)) / 1_000_000
        }
    };
    let uptime = STARTED_AT.get().map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let body = format!(
        concat!(
            "{{\"build\":\"{}\",\"version\":\"{}\",\"gitSha\":\"{}\",\"shellTag\":\"{}\",",
            "\"uptimeSecs\":{},\"clients\":{},\"casting\":{},\"castSource\":{},",
            "\"audioFrames\":{},\"videoFrames\":{},\"captureFrames\":{},",
            "\"audioErrors\":{},\"videoErrors\":{},",
            "\"lastAudioAgeMs\":{},\"lastVideoAgeMs\":{},\"lastCaptureAgeMs\":{},",
            "\"audioStalled\":{},\"captureClosed\":{},\"videoEncoderFailed\":{}}}"
        ),
        crate::BUILD_ID,
        env!("CARGO_PKG_VERSION"),
        env!("NFS_GIT_SHA"),
        build_tag(),
        uptime,
        state.clients.load(Ordering::Relaxed),
        state.cast.lock().map(|c| c.is_some()).unwrap_or(false),
        s.cast_relay.is_some(),
        h.audio_frames.load(Ordering::Relaxed),
        h.video_frames.load(Ordering::Relaxed),
        // Distinguishes a frozen picture (videoFrames climbs, captureFrames flat) from a dead encoder.
        h.capture_frames.load(Ordering::Relaxed),
        h.audio_errors.load(Ordering::Relaxed),
        h.video_errors.load(Ordering::Relaxed),
        age_ms(h.last_audio_ns.load(Ordering::Relaxed)),
        age_ms(h.last_video_ns.load(Ordering::Relaxed)),
        age_ms(h.last_capture_ns.load(Ordering::Relaxed)),
        // The straight answers, via the SAME predicate the watchdog uses so the log and this endpoint
        // can never disagree. False also means "not started yet" / "not expected to produce".
        audio_stall_is_a_fault(&state, &s),
        // Reported from the authoritative session-closed signal, NOT from frame silence — a static
        // screen legitimately delivers no frames (see MediaHealth::capture_closed). Peeked, not
        // consumed; the watchdog owns clearing it.
        h.capture_closed.load(Ordering::Relaxed),
        h.video_encoder_failed.load(Ordering::Relaxed),
    );
    (
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
}

const STATUS_HEAD: &str = "<!doctype html><html lang=en><head><meta charset=utf-8>\
<title>Newfoundsync — clients</title><meta http-equiv=refresh content=2>\
<meta name=viewport content=\"width=device-width, initial-scale=1\"><meta name=color-scheme content=dark>\
<style>body{background:#0b0f15;color:#e8eef5;font:14px system-ui,'Segoe UI',sans-serif;margin:0;padding:18px}\
h1{font-size:18px;margin:0 0 12px}.dim{color:#94a1b2}\
table{border-collapse:collapse;width:100%;max-width:780px}\
th,td{text-align:left;padding:8px 12px;border-bottom:1px solid #2a3340}\
th{color:#94a1b2;font-weight:600;font-size:12px}td{font-variant-numeric:tabular-nums}</style></head><body>";

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Make a client-supplied string safe to write into a log line. The device name arrives in HELLO from
/// any device on the LAN, so without this a client could embed newlines or ANSI escapes and forge
/// entries in the very log this change makes the authoritative record. Control characters become '.'
/// and the result is truncated — a name is for recognizing a device, not for carrying payload.
fn log_safe(s: &str) -> String {
    const MAX: usize = 64;
    let mut out: String =
        s.chars().take(MAX).map(|c| if c.is_control() { '.' } else { c }).collect();
    if s.chars().count() > MAX {
        out.push('…');
    }
    out
}

/// Headless-friendly server-side view of connected clients (the GUI mixer hangs on some
/// machines, so this gives the same visibility from any browser at `/status`). Read-only;
/// auto-refreshes every 2 s. Lists each device's name, connection state, the sync offset it
/// reported, its effective remote volume, and any calibration status.
async fn status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let mut rows = String::new();
    let mut n = 0usize;
    if let Ok(reg) = state.clients_reg.lock() {
        let mut entries: Vec<&ClientEntry> = reg.values().collect();
        // By name, then stable id — NOT by connection id, which is new on every reconnect: an Apply
        // reconnects every device at once and used to reshuffle this table each time.
        entries.sort_by(|a, b| {
            (a.name.to_lowercase(), &a.stable_id, a.conn_id).cmp(&(
                b.name.to_lowercase(),
                &b.stable_id,
                b.conn_id,
            ))
        });
        n = entries.len();
        for e in entries {
            let name = if e.name.trim().is_empty() {
                format!("Client {}", e.conn_id)
            } else {
                html_escape(&e.name)
            };
            let status_txt = if e.identified { "connected" } else { "connecting…" };
            let sync = match e.reported_trim_ms {
                Some(ms) => format!("{ms:+} ms"),
                None => format!("{:+} ms (cmd)", e.trim_ms),
            };
            let vol = format!("{}%", (e.volume * 100.0).round() as i64);
            let calib = html_escape(&e.calib_status);
            // Non-zero = this client is losing frames, i.e. the stutter is here and not the network.
            let drops = e.frames_dropped.load(Ordering::Relaxed);
            rows.push_str("<tr><td>");
            rows.push_str(&name);
            rows.push_str("</td><td>");
            rows.push_str(status_txt);
            rows.push_str("</td><td>");
            rows.push_str(&sync);
            rows.push_str("</td><td>");
            rows.push_str(&vol);
            rows.push_str(if drops > 0 { "</td><td>" } else { "</td><td class=dim>" });
            rows.push_str(&drops.to_string());
            rows.push_str("</td><td class=dim>");
            rows.push_str(&calib);
            rows.push_str("</td></tr>");
        }
    }
    if n == 0 {
        rows.push_str("<tr><td colspan=6 class=dim>No clients connected yet.</td></tr>");
    }
    let mut body = String::from(STATUS_HEAD);
    // A stalled pipeline is the one thing that must not be buried under a healthy-looking client list:
    // everything else on this page keeps reading normal while the room hears nothing.
    {
        // Same predicate as the watchdog and /health — see audio_stall_is_a_fault.
        let s = state.stream.borrow().clone();
        if audio_stall_is_a_fault(&state, &s) {
            body.push_str(
                "<p style=\"background:#3b1f1f;border:1px solid #a8443c;color:#ffd9d4;\
                 padding:10px 12px;border-radius:4px;margin:0 0 12px\">\
                 <b>Audio has stopped.</b> The pipeline was producing and is now silent — clients are \
                 still connected and will hear nothing. Check the server's capture source.</p>",
            );
        } else if s.health.capture_closed.load(Ordering::Relaxed) {
            body.push_str(
                "<p style=\"background:#362b14;border:1px solid #94690d;color:#f7edd5;\
                 padding:10px 12px;border-radius:4px;margin:0 0 12px\">\
                 <b>The screen-capture session was closed.</b> The shared window or display is gone, so \
                 clients see a frozen picture. Re-pick the video source.</p>",
            );
        }
    }
    body.push_str("<h1>Connected clients <span class=dim>(");
    body.push_str(&n.to_string());
    body.push_str(")</span></h1><table><thead><tr><th>Device</th><th>Status</th><th>Sync</th><th>Volume</th><th>Dropped</th><th>Calibration</th></tr></thead><tbody>");
    body.push_str(&rows);
    // Build identity in the footer: this page is the documented headless diagnostic surface, so it has
    // to be able to tell you WHICH server you're looking at.
    body.push_str("</tbody></table><p class=dim>Auto-refreshes every 2 s · server-side view (works headless) · build ");
    body.push_str(&html_escape(crate::BUILD_ID));
    body.push_str(" · <a href=/health style=color:#94a1b2>/health</a></p></body></html>");
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
        body,
    )
}

async fn service_worker() -> impl IntoResponse {
    // no-cache so the browser always revalidates the SW script and picks up updates.
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        service_worker_body(),
    )
}

async fn manifest() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json; charset=utf-8"),
            // no-cache: it's part of build_tag now, so a rebuilt manifest must not be masked by
            // heuristic/HTTP caching (every other shell route is no-cache too).
            (header::CACHE_CONTROL, "no-cache"),
        ],
        manifest_body(),
    )
}

fn png(bytes: &'static [u8]) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")], bytes)
}
async fn favicon_png() -> impl IntoResponse {
    png(FAVICON_PNG)
}
async fn icon_128_png() -> impl IntoResponse {
    png(ICON_128_PNG)
}
async fn icon_256_png() -> impl IntoResponse {
    png(ICON_256_PNG)
}
async fn icon_512_png() -> impl IntoResponse {
    png(ICON_512_PNG)
}
async fn icon_512_maskable_png() -> impl IntoResponse {
    png(ICON_512_MASKABLE_PNG)
}

/// Whether a browser's `Origin` header names the same host:port as its `Host` header.
///
/// WebSockets are exempt from CORS, so without this any web page the operator (or a guest) opens
/// could connect to `/ws` and cast into every speaker. Every legitimate client — the web app, the
/// TV app's pages — is served by this server, so its Origin is always this server.
fn origin_matches_host(origin: &str, host: &str) -> bool {
    let Some(rest) = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"))
    else {
        return false; // "null" (sandboxed iframes, file://) or anything unexpected
    };
    !host.is_empty() && rest.eq_ignore_ascii_case(host)
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    // Browsers always send Origin on a WebSocket handshake; non-browser tools may omit it. A missing
    // Origin is allowed: this check stops drive-by web pages, not a script someone runs on the LAN.
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
        let same = origin.to_str().is_ok_and(|o| origin_matches_host(o, host));
        if !same {
            tracing::warn!(?origin, host, "refused a WebSocket from another site's page");
            return axum::http::StatusCode::FORBIDDEN.into_response();
        }
    }
    // `?pcm=1`: the TV app's sound-only page. It has no WebCodecs (plain HTTP), so it is sent PCM.
    let pcm = query.as_deref().is_some_and(|q| q.split('&').any(|kv| kv == "pcm=1"));
    // Cap WS message/frame size well below tungstenite's 64 MiB default so a malicious/buggy caster
    // can't force huge per-message allocations (each fanned out to every receiver). Above any legit
    // payload (see MAX_UP_* — largest is a 4 MiB video AU).
    ws.max_message_size(8 * 1024 * 1024)
        .max_frame_size(8 * 1024 * 1024)
        .on_upgrade(move |socket| ws_client(socket, state, pcm))
        .into_response()
}

/// Removes this client from the registry and decrements the connected-client
/// count on drop — so both stay correct even if the serve task panics mid-flight.
struct ClientGuard {
    clients: Arc<AtomicUsize>,
    reg: ClientRegistry,
    cast: CastState,
    conn_id: u64,
}
impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.clients.fetch_sub(1, Ordering::Relaxed);
        if let Ok(mut reg) = self.reg.lock() {
            reg.remove(&self.conn_id);
        }
        // If this was the active caster, free the slot so another client can claim it.
        if let Ok(mut slot) = self.cast.lock() {
            if *slot == Some(self.conn_id) {
                *slot = None;
            }
        }
    }
}

async fn ws_client(socket: WebSocket, state: Arc<AppState>, pcm: bool) {
    let n = state.clients.fetch_add(1, Ordering::Relaxed) + 1;
    let conn_id = state.next_id.fetch_add(1, Ordering::Relaxed);
    tracing::info!(conn_id, clients = n, "client connected");
    // Per-client push channel: the GUI sends control frames (e.g. SET_VOLUME) here,
    // and this client's serve() loop forwards them over the socket.
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    if let Ok(mut reg) = state.clients_reg.lock() {
        reg.insert(
            conn_id,
            ClientEntry {
                conn_id,
                stable_id: String::new(),
                name: String::new(),
                ctrl_tx,
                volume: 1.0,
                trim_ms: 0,
                reported_trim_ms: None,
                calib_status: String::new(),
                identified: false,
                stream_info: None,
                frames_dropped: Arc::new(AtomicU64::new(0)),
                pcm,
                tv_report: String::new(),
            },
        );
    }
    let _guard = ClientGuard {
        clients: state.clients.clone(),
        reg: state.clients_reg.clone(),
        cast: state.cast.clone(),
        conn_id,
    };
    serve(socket, &state, conn_id, ctrl_rx, pcm).await;
}

/// Per-connection sliding ~1 s byte-rate limiter for caster uplinks. Returns true once the caster has
/// exceeded `budget` bytes in the current window (→ evict the abuser). `budget` is derived per-connection
/// from the server-dictated bitrate (see serve()), so legitimate high-quality casts don't false-trip.
fn uplink_rate_exceeded(
    win_start: &mut std::time::Instant,
    win_bytes: &mut usize,
    add: usize,
    budget: usize,
) -> bool {
    if win_start.elapsed().as_millis() >= 1000 {
        *win_start = std::time::Instant::now();
        *win_bytes = 0;
    }
    *win_bytes += add;
    *win_bytes > budget
}

/// Why a client's `serve()` loop ended. Every exit path sets one of these and the loop logs a single
/// line on the way out, so the failures this tool actually has in the field are distinguishable in the
/// log instead of all looking like an ordinary disconnect: "my phone keeps dropping" (`WriteFailed` /
/// `QueueFull`), "the cast won't start" (`VideoOnAudioOnly`), "it stopped after a minute"
/// (`UplinkRate`). One variant per `break` — the alternative is 18 scattered log statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// Peer closed the socket — normal (tab closed, navigated away, device slept).
    PeerClosed,
    /// Socket read error.
    SocketError,
    /// The write task ended: a send error or the `WRITE_TIMEOUT` deadline (wedged/half-open peer).
    WriteFailed,
    /// Source swapped or server shutting down; the browser reconnects on its own. Normal.
    SourceSwapped,
    /// Couldn't deliver the config as the first frame.
    ConfigSendFailed,
    /// Outbound queue was full pushing a control/clock/grant frame — this client is far behind.
    QueueFull,
    /// Uplink audio payload over `MAX_UP_AUDIO_BYTES`.
    OversizeAudio,
    /// Uplink video access unit over `MAX_UP_VIDEO_BYTES`.
    OversizeVideo,
    /// Caster exceeded its per-connection byte-rate budget.
    UplinkRate,
    /// A caster pushed video at an audio-only stream.
    VideoOnAudioOnly,
}

impl Exit {
    /// A tripped abuse/limit guard. Logged at `warn` because a false positive here silently evicts a
    /// legitimate client, and until now left no trace at all.
    fn is_guard(self) -> bool {
        matches!(
            self,
            Exit::OversizeAudio | Exit::OversizeVideo | Exit::UplinkRate | Exit::VideoOnAudioOnly
        )
    }

    /// True for endings that are expected in normal operation (logged at `debug`).
    fn is_normal(self) -> bool {
        matches!(self, Exit::PeerClosed | Exit::SourceSwapped)
    }

    fn label(self) -> &'static str {
        match self {
            Exit::PeerClosed => "peer closed",
            Exit::SocketError => "socket error",
            Exit::WriteFailed => "write failed or timed out",
            Exit::SourceSwapped => "source swapped",
            Exit::ConfigSendFailed => "config send failed",
            Exit::QueueFull => "outbound queue full (client too far behind)",
            Exit::OversizeAudio => "oversize uplink audio payload",
            Exit::OversizeVideo => "oversize uplink video access unit",
            Exit::UplinkRate => "uplink byte-rate budget exceeded",
            Exit::VideoOnAudioOnly => "video uplink on an audio-only stream",
        }
    }
}

/// True when `b` is an audio/video frame whose PTS is more than `deadline_ns` in the past at `now_ns`:
/// every client schedules a frame to play at PTS + its buffer, so by then it is useless to send.
/// An audio frame `[MSG_AUDIO][pts: 8][opus]` re-encoded as `[MSG_AUDIO][pts: 8][s16le PCM]`, for a
/// Cast page. A packet that fails to decode becomes a frame of silence at the same timestamp, so the
/// page's schedule keeps its cadence instead of closing the gap.
fn opus_frame_to_pcm(dec: &mut newfoundsync_core::codec::Decoder, frame: &[u8]) -> Vec<u8> {
    if frame.len() < 9 || frame[0] != crate::media::MSG_AUDIO {
        return frame.to_vec();
    }
    let pcm = dec.decode(&frame[9..]).unwrap_or_else(|_| dec.silence());
    let mut out = Vec::with_capacity(9 + pcm.len() * 2);
    out.extend_from_slice(&frame[..9]);
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn media_frame_expired(b: &[u8], now_ns: i64, deadline_ns: i64) -> bool {
    use crate::media::{MSG_AUDIO, MSG_VIDEO};
    if b.len() < 9 || (b[0] != MSG_AUDIO && b[0] != MSG_VIDEO) {
        return false;
    }
    let pts = i64::from_be_bytes(b[1..9].try_into().unwrap());
    now_ns > pts.saturating_add(deadline_ns)
}

/// Classify a failed `out_tx.try_send`. A FULL queue means this client is too far behind; a CLOSED
/// channel means the write task already died (write error or `WRITE_TIMEOUT`). Collapsing both into
/// "queue full" blames a slow client for what is really a dead peer — the exact kind of
/// misattribution this logging exists to prevent.
fn send_exit<T>(e: mpsc::error::TrySendError<T>) -> Exit {
    match e {
        mpsc::error::TrySendError::Full(_) => Exit::QueueFull,
        mpsc::error::TrySendError::Closed(_) => Exit::WriteFailed,
    }
}

async fn serve(
    socket: WebSocket,
    state: &AppState,
    conn_id: u64,
    mut ctrl_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pcm: bool,
) {
    let (sender, mut receiver) = socket.split();

    // Snapshot the active stream at connect time.
    let mut stream_rx = state.stream.clone();
    let active = stream_rx.borrow_and_update().clone();

    // All outbound frames go through a BOUNDED channel drained by a dedicated write task, so a slow /
    // non-reading client can never block this loop — it must stay live to observe disconnects and free
    // the caster slot + registry entry (via ClientGuard) on return. Each socket write is timeout-bounded,
    // so a wedged / half-open peer is evicted within WRITE_TIMEOUT rather than holding the slot forever.
    // Per-connection counters + a start instant, so the exit line can report how long this client
    // lasted and how many frames it never got.
    let started = std::time::Instant::now();
    let dropped = state
        .clients_reg
        .lock()
        .ok()
        .and_then(|reg| reg.get(&conn_id).map(|e| e.frames_dropped.clone()))
        .unwrap_or_default();

    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUT_QUEUE);
    let (video_tx, mut video_rx) = mpsc::channel::<Message>(VIDEO_QUEUE);
    let deadline_ns = active.buffer_ms.max(0) * 1_000_000;
    let write_dropped = dropped.clone();
    let mut write_handle = tokio::spawn(async move {
        let mut sender = sender;
        loop {
            // `biased`: drain the priority queue (config/control/clock/audio) before any video.
            let mut msg = tokio::select! {
                biased;
                Some(m) = out_rx.recv() => m,
                Some(m) = video_rx.recv() => m,
                else => break,
            };
            // Clock reply: re-stamp t3 (the server's send instant) HERE, at the socket, not where the
            // reply was queued. Time spent waiting in the queue happens after t3 was taken, so the
            // client counted it as downlink delay — biasing its clock offset by half the wait, by a
            // different amount on every device (it scales with each link's backlog).
            if let Message::Binary(b) = &mut msg {
                if b.len() == 17 && b[0] == MSG_CLOCK_RSP {
                    b[9..17].copy_from_slice(&mono_now().to_be_bytes());
                }
                // Past its playout deadline: the client would only skip it (or worse, play it late
                // until it noticed). The queues are deep enough to hold more than a buffer's worth, so
                // this — not the queue size — is what keeps a slow link from delivering stale media.
                if media_frame_expired(b, mono_now(), deadline_ns) {
                    write_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            match tokio::time::timeout(WRITE_TIMEOUT, sender.send(msg)).await {
                Ok(Ok(())) => {}
                _ => break, // write error OR deadline exceeded → peer is dead (drops sender → socket closes)
            }
        }
    });

    // The TV app's sound-only page gets PCM (it has no WebCodecs), decoded here from the stream's Opus,
    // and no video (it could not decode that either).
    let mut pcm_decoder = if pcm && active.audio_codec == "opus" {
        match newfoundsync_core::codec::Decoder::new(newfoundsync_core::codec::CodecKind::Opus) {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!(
                    conn_id,
                    "TV sound-only page: no Opus decoder ({e:#}); it will hear nothing"
                );
                None
            }
        }
    } else {
        None
    };
    let config_json = if pcm {
        active.config_json.replace("\"video\":true", "\"video\":false")
    } else {
        active.config_json.clone()
    };

    // Config must be the client's first frame; the queue is empty so it lands immediately.
    if out_tx.send(Message::Text(config_json)).await.is_err() {
        write_handle.abort();
        tracing::warn!(conn_id, reason = Exit::ConfigSendFailed.label(), "client evicted");
        return;
    }
    let mut arx = active.audio_tx.subscribe();
    let mut vrx = active.video_tx.subscribe();

    // Per-connection uplink rate window + budget (caster-abuse guard, see uplink_rate_exceeded). The
    // budget is derived from the bitrate the SERVER dictates to this caster (video_kbps + audio_bps) with
    // ~3x keyframe-burst headroom, floored for audio-only casts — so no operator quality preset (up to the
    // 80 Mbps video clamp) false-trips it, while a genuinely abusive flood is still cut off.
    let mut win_start = std::time::Instant::now();
    let mut win_bytes: usize = 0;
    let uplink_budget = active
        .cast_relay
        .as_deref()
        .map(|r| ((r.video_kbps as usize * 1000 + r.audio_bps as usize) / 8) * 3)
        .unwrap_or(0)
        .max(UPLINK_MIN_BUDGET_BYTES);

    // Set by whichever path ends the loop; logged once on exit (see `Exit`).
    let mut exit = Exit::PeerClosed;

    // Caster-liveness: the last time an uplink frame arrived from this connection, checked on a tick so
    // a vanished caster's slot is reclaimed (see CAST_IDLE_TIMEOUT). Only meaningful while we hold the
    // slot; a plain listener is never evicted by this.
    let mut last_uplink = std::time::Instant::now();
    let mut idle_check = tokio::time::interval(std::time::Duration::from_secs(2));
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            // Reclaim the single cast slot from a caster that stopped sending without disconnecting.
            _ = idle_check.tick() => {
                let holds_slot = state.cast.lock().map(|s| *s == Some(conn_id)).unwrap_or(false);
                if holds_slot && last_uplink.elapsed() > CAST_IDLE_TIMEOUT {
                    if let Ok(mut slot) = state.cast.lock() {
                        if *slot == Some(conn_id) {
                            *slot = None;
                        }
                    }
                    tracing::warn!(
                        conn_id,
                        idle_secs = last_uplink.elapsed().as_secs(),
                        "cast slot reclaimed — the caster stopped sending without disconnecting \
                         (device asleep / Wi-Fi dropped); another device can cast now"
                    );
                    // Tell it too, so its own UI stops claiming it is casting if it ever comes back.
                    let _ = out_tx.try_send(Message::Binary(cast_stop_msg()));
                }
            }
            // The write task ended (write error or timeout) → the peer is gone; tear down.
            _ = &mut write_handle => { exit = Exit::WriteFailed; break }
            // The source was swapped (or the server is shutting down) — drop this
            // client so the browser reconnects and picks up the new stream.
            _ = stream_rx.changed() => { exit = Exit::SourceSwapped; break }
            // GUI → this client: forward a server-pushed control frame (e.g. SET_VOLUME).
            Some(msg) = ctrl_rx.recv() => {
                // queue full (too far behind) or closed (write task dead) → evict
                if let Err(e) = out_tx.try_send(Message::Binary(msg)) { exit = send_exit(e); break; }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_CLOCK_REQ) => {
                        // True 4-timestamp NTP: t2 = the instant we dequeued the request, t3 = the
                        // instant just before we send the reply. The client cancels (t3 - t2) server
                        // dwell out of BOTH its offset and its RTT, removing the per-device DC bias the
                        // old single-stamp scheme baked in. Reply: [tag][t2 i64 BE][t3 i64 BE]. The t3
                        // stamped here is provisional: the write task re-stamps it at the socket.
                        let t2 = mono_now();
                        let mut r = Vec::with_capacity(17);
                        r.push(MSG_CLOCK_RSP);
                        r.extend_from_slice(&t2.to_be_bytes());
                        let t3 = mono_now();
                        r.extend_from_slice(&t3.to_be_bytes());
                        if let Err(e) = out_tx.try_send(Message::Binary(r)) { exit = send_exit(e); break; }
                    }
                    // Calibration progress report (CALIB_CTRL STATUS) → store for the GUI.
                    Some(Ok(Message::Binary(b)))
                        if b.first() == Some(&MSG_CALIB_CTRL) && b.get(1) == Some(&CALIB_SUB_STATUS) =>
                    {
                        let text = client_text(&b[2..], MAX_CALIB_STATUS_CHARS);
                        if let Ok(mut reg) = state.clients_reg.lock() {
                            if let Some(e) = reg.get_mut(&conn_id) {
                                e.calib_status = text;
                            }
                        }
                    }
                    // Client → server: report its actual effective sync offset (i32 LE ms),
                    // so the GUI can show each device's real sync rather than the commanded 0.
                    Some(Ok(Message::Binary(b)))
                        if b.first() == Some(&MSG_CLIENT_SYNC) && b.len() >= 5 =>
                    {
                        let ms = i32::from_le_bytes([b[1], b[2], b[3], b[4]]);
                        if let Ok(mut reg) = state.clients_reg.lock() {
                            if let Some(e) = reg.get_mut(&conn_id) {
                                e.reported_trim_ms = Some(ms);
                            }
                        }
                    }
                    // The TV app page's report on the TV it runs on → log it and keep it. Size-capped and
                    // sanitized.
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_TV_REPORT) => {
                        let text: String = String::from_utf8_lossy(&b[1..b.len().min(1 + MAX_TV_REPORT_BYTES)])
                            .chars()
                            .filter(|c| !c.is_control())
                            .collect();
                        tracing::info!(conn_id, report = %text, "TV report");
                        if let Ok(mut reg) = state.clients_reg.lock() {
                            if let Some(e) = reg.get_mut(&conn_id) {
                                e.tv_report = text;
                            }
                        }
                    }
                    // Identify this connection so the GUI can name it and remember
                    // its volume across reconnects (matched by stable_id).
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_HELLO) => {
                        if let Some((stable_id, name)) = parse_hello(&b) {
                            let mut shown = String::new();
                            if let Ok(mut reg) = state.clients_reg.lock() {
                                if let Some(e) = reg.get_mut(&conn_id) {
                                    e.name = if name.trim().is_empty() {
                                        format!("Client {conn_id}")
                                    } else {
                                        name
                                    };
                                    e.stable_id = stable_id;
                                    e.identified = true;
                                    shown = e.name.clone();
                                }
                            }
                            // Ties this conn_id to a human-recognizable device for every later log
                            // line. Sanitized: the name is client-supplied (see log_safe).
                            tracing::info!(conn_id, name = %log_safe(&shown), "client identified");
                        }
                    }
                    // Web cast: a client claims the single caster slot. Granted only when the active
                    // source is a web uplink (cast_relay present) AND the slot is free (or already ours).
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_CAST_REQUEST) => {
                        // `fresh` distinguishes a NEW claim from an idempotent re-request. It matters
                        // for the idle clock below: re-stamping on every re-request would let a client
                        // hold the single slot indefinitely by re-asking, never sending a frame, and
                        // never being reclaimed.
                        let mut fresh = false;
                        let granted = active.cast_relay.is_some()
                            && state
                                .cast
                                .lock()
                                .map(|mut slot| match *slot {
                                    None => {
                                        *slot = Some(conn_id);
                                        fresh = true;
                                        true
                                    }
                                    Some(c) => c == conn_id, // re-request is idempotent; else taken
                                })
                                .unwrap_or(false);
                        let msg = cast_grant_msg(granted, active.cast_relay.as_deref());
                        // A denial is a real support question ("why won't my phone cast?") — record
                        // whether the source even allows casting vs. the slot already being taken.
                        if !granted {
                            tracing::info!(
                                conn_id,
                                castable = active.cast_relay.is_some(),
                                "cast request denied (no web-uplink source, or slot already taken)"
                            );
                        } else {
                            tracing::info!(conn_id, fresh, "cast slot granted");
                            // Start the idle clock only on a FRESH claim: the caster still has to get
                            // through a screen/mic permission prompt before its first frame, and that
                            // must not count against it. An idempotent re-request must NOT refresh it,
                            // or the reclaim could be dodged forever without ever casting.
                            if fresh {
                                last_uplink = std::time::Instant::now();
                            }
                        }
                        if let Err(e) = out_tx.try_send(Message::Binary(msg)) { exit = send_exit(e); break; }
                    }
                    // Web cast: the active caster's uploaded Opus packet → re-stamp + fan out.
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_UP_AUDIO) && b.len() > 1 => {
                        let is_caster = state.cast.lock().map(|s| *s == Some(conn_id)).unwrap_or(false);
                        if is_caster {
                            // oversize payload → protocol abuse, evict
                            if b.len() - 1 > MAX_UP_AUDIO_BYTES { exit = Exit::OversizeAudio; break; }
                            if uplink_rate_exceeded(&mut win_start, &mut win_bytes, b.len(), uplink_budget) {
                                exit = Exit::UplinkRate;
                                break;
                            }
                            if let Some(relay) = active.cast_relay.as_deref() {
                                relay.push_audio(&b[1..]);
                                last_uplink = std::time::Instant::now(); // caster is alive
                            }
                        }
                    }
                    // Web cast: the active caster's uploaded H.264 access unit → re-stamp + fan out (Phase 2).
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_UP_VIDEO) && b.len() > 2 => {
                        let is_caster = state.cast.lock().map(|s| *s == Some(conn_id)).unwrap_or(false);
                        if is_caster {
                            if let Some(relay) = active.cast_relay.as_deref() {
                                // audio-only stream must never relay video → evict
                                if !relay.video_on { exit = Exit::VideoOnAudioOnly; break; }
                                // oversize access unit → evict
                                if b.len() - 2 > MAX_UP_VIDEO_BYTES { exit = Exit::OversizeVideo; break; }
                                if uplink_rate_exceeded(&mut win_start, &mut win_bytes, b.len(), uplink_budget) {
                                    exit = Exit::UplinkRate;
                                    break;
                                }
                                relay.push_video(&b[2..]); // key flag re-derived server-side, not trusted from b[1]
                                last_uplink = std::time::Instant::now(); // caster is alive
                            }
                        }
                    }
                    // Web cast: client stops casting → free the slot for the next claimant.
                    Some(Ok(Message::Binary(b))) if b.first() == Some(&MSG_CAST_STOP) => {
                        if let Ok(mut slot) = state.cast.lock() {
                            if *slot == Some(conn_id) {
                                *slot = None;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break, // stays Exit::PeerClosed (the initial value)
                    Some(Err(_)) => { exit = Exit::SocketError; break }
                    _ => {} // ping/pong/text — ignore
                }
            }
            audio = arx.recv() => {
                match audio {
                    Ok(frame) => match out_tx.try_send(Message::Binary(match pcm_decoder.as_mut() {
                        Some(dec) => opus_frame_to_pcm(dec, &frame),
                        None => (*frame).clone(),
                    })) {
                        Ok(()) => {}
                        // client behind; drop this frame (like Lagged) — counted, not silent
                        Err(mpsc::error::TrySendError::Full(_)) => { dropped.fetch_add(1, Ordering::Relaxed); }
                        Err(mpsc::error::TrySendError::Closed(_)) => { exit = Exit::WriteFailed; break }
                    },
                    // The broadcast ring overwrote `n` frames before this task read them. tokio hands
                    // us the count and it used to be thrown away — it's the objective measure of
                    // "this client can't keep up".
                    Err(broadcast::error::RecvError::Lagged(n)) => { dropped.fetch_add(n, Ordering::Relaxed); }
                    Err(broadcast::error::RecvError::Closed) => { exit = Exit::SourceSwapped; break }
                }
            }
            video = vrx.recv(), if !pcm => {
                match video {
                    Ok(frame) => match video_tx.try_send(Message::Binary((*frame).clone())) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => { dropped.fetch_add(1, Ordering::Relaxed); }
                        Err(mpsc::error::TrySendError::Closed(_)) => { exit = Exit::WriteFailed; break }
                    },
                    Err(broadcast::error::RecvError::Lagged(n)) => { dropped.fetch_add(n, Ordering::Relaxed); }
                    Err(broadcast::error::RecvError::Closed) => { exit = Exit::SourceSwapped; break }
                }
            }
        }
    }
    write_handle.abort(); // stop the write task; out_tx drops here too, closing the channel

    // ONE line per disconnect, carrying the reason, how long the client lasted, and how many frames it
    // never received. Previously every one of these paths returned in silence.
    let n_dropped = dropped.load(Ordering::Relaxed);
    // One decimal: these lines are read by a human scanning for "how long did it last", and raw f32
    // precision (1.0200855731964111) is just noise.
    let secs = (started.elapsed().as_secs_f32() * 10.0).round() / 10.0;
    if exit.is_guard() {
        tracing::warn!(
            conn_id,
            reason = exit.label(),
            secs,
            dropped = n_dropped,
            "client evicted by a limit guard"
        );
    } else if exit.is_normal() {
        // `info`, not `debug`: "client connected" is logged at info, so hiding the matching
        // disconnect would leave every session looking like it never ended at the default level —
        // and a connect/disconnect pair is once per client, not a hot path.
        tracing::info!(
            conn_id,
            reason = exit.label(),
            secs,
            dropped = n_dropped,
            "client disconnected"
        );
    } else {
        tracing::warn!(
            conn_id,
            reason = exit.label(),
            secs,
            dropped = n_dropped,
            "client disconnected abnormally"
        );
    }
    if n_dropped > 0 {
        // Surfaced separately at warn: a client that dropped frames is the answer to "why does it
        // stutter on my phone" — and it's invisible if the disconnect itself was normal.
        tracing::warn!(conn_id, dropped = n_dropped, secs, "client fell behind and lost frames");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn websocket_origin_must_be_this_server() {
        use super::origin_matches_host as ok;
        assert!(ok("https://192.168.1.5:47001", "192.168.1.5:47001"));
        assert!(ok("http://192.168.1.5:47002", "192.168.1.5:47002"));
        assert!(ok("http://MyPC.local:47002", "mypc.local:47002"), "hosts are case-insensitive");
        assert!(!ok("http://evil.example", "192.168.1.5:47002"), "another site");
        assert!(!ok("http://192.168.1.5:8080", "192.168.1.5:47002"), "another port");
        assert!(!ok("null", "192.168.1.5:47002"), "sandboxed or file:// page");
        assert!(!ok("http://192.168.1.5:47002", ""), "no Host header");
    }

    #[test]
    fn hello_is_bounded_and_its_id_checked() {
        let hello = |id: &[u8], name: &[u8]| {
            let mut b = vec![0x21, id.len() as u8];
            b.extend_from_slice(id);
            b.extend_from_slice(name);
            super::parse_hello(&b)
        };
        assert_eq!(
            hello(b"c8k2j9x1lz3f0ab", b"Kitchen\n\tPhone"),
            Some(("c8k2j9x1lz3f0ab".into(), "KitchenPhone".into()))
        );
        let (_, long) = hello(b"tv-0a1b", &vec![b'x'; 8 * 1024 * 1024]).unwrap();
        assert_eq!(long.chars().count(), super::MAX_CLIENT_NAME_CHARS);
        assert!(hello(b"", b"x").is_none(), "empty id");
        assert!(hello(b"a|b", b"x").is_none(), "id would break a settings key");
        assert!(hello(&[0xff, 0xfe], b"x").is_none(), "id is not UTF-8");
        assert!(super::parse_hello(&[0x21, 9, b'a']).is_none(), "truncated");
    }

    #[test]
    fn client_text_drops_controls_and_caps_length() {
        assert_eq!(super::client_text("é\u{7}ok".as_bytes(), 10), "éok");
        assert_eq!(super::client_text(&[b'a'; 1000], 5), "aaaaa");
        assert_eq!(super::client_text("ééé".as_bytes(), 2), "éé");
    }

    #[test]
    fn tv_app_params_are_read_and_checked() {
        let p = super::tv_app_params(Some("app=1&id=tv-0a1b2c&name=Living+Room%20TV")).unwrap();
        assert_eq!(p, ("tv-0a1b2c".to_string(), "Living Room TV".to_string()));
        assert!(super::tv_app_params(Some("id=tv-0a1b2c&name=x")).is_none(), "not the app");
        assert!(
            super::tv_app_params(Some("app=1&id=../../etc&name=x")).is_none(),
            "id is not a plain token"
        );
        assert_eq!(super::tv_app_params(Some("app=1&id=tv-1")).unwrap().1, "Android TV");
        assert!(super::tv_app_params(None).is_none());
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(super::percent_decode("a%20b+c"), "a b c");
        assert_eq!(super::percent_decode("caf%C3%A9"), "café");
        assert_eq!(super::percent_decode("100%"), "100%");
        assert_eq!(super::percent_decode("%zz"), "%zz");
    }

    #[test]
    fn cert_fingerprint_is_sha256_hex_of_the_der() {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let fp = super::cert_fingerprint(certified.cert.pem().as_bytes()).unwrap();
        let want: String =
            ring::digest::digest(&ring::digest::SHA256, certified.cert.der().as_ref())
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        assert_eq!(fp, want);
        assert_eq!(fp.len(), 64);
        assert!(super::cert_fingerprint(b"not a certificate").is_none());
    }

    #[test]
    fn tv_app_page_is_hands_free_with_video() {
        let page =
            super::tv_app_page_body("<html lang=\"en\"><head></head>", "tv-1", "Den TV</script>");
        assert!(page.contains("class=\"handsfree tv\""));
        assert!(page.contains("window.NFS_TV"));
        assert!(!page.contains("NFS_PCM"), "not the PCM page: it decodes with WebCodecs");
        assert!(!page.contains("Den TV</script>"));
    }

    #[test]
    fn tv_sound_page_cannot_break_out_of_its_script() {
        let page = super::tv_sound_page_body(
            "<html lang=\"en\"><head></head>",
            Some(("tv-1", "</script><b>")),
        );
        assert!(!page.contains("</script><b>"));
        assert!(page.contains("window.NFS_APP"));
        assert!(page.contains("window.NFS_PCM = true"));
        assert!(page.contains("class=\"handsfree\""));
    }

    #[test]
    fn tv_port_is_the_next_one() {
        assert_eq!(super::tv_port(47000), 47001);
        assert_eq!(super::tv_port(u16::MAX), u16::MAX - 1);
    }

    use super::*;
    use crate::media::{MSG_AUDIO, MSG_VIDEO};

    #[test]
    fn clients_are_told_what_the_source_is_doing() {
        // Local source, sound flowing: nothing to say.
        assert_eq!(stream_info_flags(false, false, false, 0), 0);
        // The gap between two songs is not "nothing is playing" ...
        assert_eq!(stream_info_flags(false, false, false, SILENT_AFTER_TICKS - 1), 0);
        // ... but several seconds of silence is.
        assert_eq!(stream_info_flags(false, false, false, SILENT_AFTER_TICKS), INFO_SILENT);
        // A stalled pipeline is a fault, which the client reports itself; never "just silent".
        assert_eq!(stream_info_flags(false, false, true, 60), 0);
        // A cast source: waiting until somebody holds the slot, and never judged silent.
        assert_eq!(stream_info_flags(true, false, false, 60), INFO_AWAITING_CAST);
        assert_eq!(stream_info_flags(true, true, false, 60), 0);
    }

    #[test]
    fn media_past_its_playout_deadline_is_expired_and_nothing_else_is() {
        let pts: i64 = 10_000_000_000;
        let buf = 3_000_000_000;
        let mut audio = vec![MSG_AUDIO];
        audio.extend_from_slice(&pts.to_be_bytes());
        audio.push(0xAA);
        assert!(
            !media_frame_expired(&audio, pts + buf, buf),
            "exactly at the deadline is still playable"
        );
        assert!(media_frame_expired(&audio, pts + buf + 1, buf));
        let mut video = audio.clone();
        video[0] = MSG_VIDEO;
        assert!(media_frame_expired(&video, pts + buf + 1, buf));
        let mut clock = vec![MSG_CLOCK_RSP];
        clock.extend_from_slice(&0i64.to_be_bytes());
        clock.extend_from_slice(&0i64.to_be_bytes());
        assert!(!media_frame_expired(&clock, i64::MAX, buf), "control frames are never dropped");
        assert!(
            !media_frame_expired(&[MSG_AUDIO, 1, 2], i64::MAX, buf),
            "a short frame is not parsed"
        );
    }
}
