// @ts-check
// Playwright config for the Newfoundsync web-client end-to-end / full-loop tests.
//
// It boots the REAL server binary headless over plain HTTP on localhost (localhost is a secure
// context, so WebCodecs + getUserMedia + service-worker APIs all work without a TLS cert) and drives
// the actual embedded client. This is the integration coverage the Rust unit tests can't reach — the
// browser lifecycle (reload / cache / service worker / Start gate / decode / WS cleanup) that has been
// the real source of bugs.
//
// Run:   npm test                 (all installed browser projects)
//        npm run test:chromium     (Chromium only — fastest)
//        npm run test:headed       (watch it drive a real window)
// Point at a specific binary:  NFS_EXE=/path/to/newfoundsync[.exe] npm test
const { defineConfig, devices } = require('@playwright/test');
const path = require('path');

const IS_WIN = process.platform === 'win32';
const DEFAULT_EXE = path.resolve(
  __dirname,
  '..',
  'target',
  'release',
  IS_WIN ? 'newfoundsync.exe' : 'newfoundsync'
);
const EXE = process.env.NFS_EXE || DEFAULT_EXE;
const PORT = Number(process.env.NFS_PORT || 47155);
const BASE = `http://localhost:${PORT}`;

// This suite exists to validate the shell that is COMPILED INTO the binary. Playwright spawns the
// webServer with this process's environment inherited, so a developer who has followed the dev-loop
// instructions (`NFS_WEB_DIR=crates/desktop/web`) would otherwise have those exports leak in and the
// server would serve the files from DISK instead — the suite would go green on a shell that was never
// built in. That's precisely the tested-one-thing-shipped-another failure the harness is here to
// prevent, so scrub it before the server starts.
//
// Deleted rather than set to '': an empty value is still "set", and the server logs an error for a
// non-directory path, which would be noise on every clean run.
if (process.env.NFS_WEB_DIR) {
  console.warn(
    '[playwright] NFS_WEB_DIR was set (%s) — ignoring it so the tests exercise the EMBEDDED web client.',
    process.env.NFS_WEB_DIR
  );
  delete process.env.NFS_WEB_DIR;
}

module.exports = defineConfig({
  testDir: './tests',
  // The reload loop reloads the page many times; give tests room. Individual asserts still fail fast.
  timeout: 120_000,
  expect: { timeout: 15_000 },
  // One shared server + one client-state machine per run — keep it serial so tests don't fight.
  fullyParallel: false,
  workers: 1,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  reporter: [['list'], ['html', { open: 'never' }]],
  use: {
    baseURL: BASE,
    trace: 'retain-on-failure',
    video: 'retain-on-failure',
  },
  // Each engine gets its own way past the autoplay gate and the getUserMedia permission prompt, so the
  // app's audio-unlock and calibration/cast paths don't stall headless. The flags are per engine
  // because they are not portable: WebKit refuses to launch at all on an unknown Chromium switch
  // ("Unknown option --autoplay-policy"), and Firefox ignores them and keeps blocking audio.
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: {
          args: [
            '--autoplay-policy=no-user-gesture-required',
            '--use-fake-ui-for-media-stream',
            '--use-fake-device-for-media-stream',
          ],
        },
      },
    },
    // WebKit ≈ Safari's engine. It runs the shell / cache / service-worker / reload / idle lifecycle
    // (where the real breakage has lived) — closing the "only ever tested on Chrome" gap. Its
    // WebCodecs is incomplete, so the Start/decode smoke self-scopes to chromium (see smoke.spec.js).
    // No launch flags: Playwright's WebKit takes none of these, and specs that need audio skip it.
    { name: 'webkit', use: { ...devices['Desktop Safari'] } },
    // Firefox runs in CI (Linux). On the Windows build box it once hit a local `spawn UNKNOWN`
    // launch error; there, use --project=chromium (or webkit) instead of running everything.
    {
      name: 'firefox',
      use: {
        ...devices['Desktop Firefox'],
        launchOptions: {
          firefoxUserPrefs: {
            'media.autoplay.default': 0, // 0 = allow audible autoplay
            'media.autoplay.block-webaudio': false, // let an AudioContext start without a gesture
            'media.navigator.streams.fake': true, // fake mic/camera
            'media.navigator.permission.disabled': true, // no getUserMedia prompt
          },
        },
      },
    },
  ],
  // Boot the real server for the duration of the run, then kill it. `--capture web` (web-uplink relay)
  // needs NO local audio device, so this runs identically on the Windows build box and on headless
  // Linux CI; the client still connects + serves, and the specs assert on state, not sound.
  webServer: {
    command: `"${EXE}" --headless --insecure-http --capture web --port ${PORT}`,
    url: `${BASE}/version`,
    reuseExistingServer: !process.env.CI,
    timeout: 30_000,
    stdout: 'pipe',
    stderr: 'pipe',
  },
});
