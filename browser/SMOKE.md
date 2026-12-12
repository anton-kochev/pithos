# Docker Desktop acceptance checklist (not yet executed)

Run on Apple Silicon macOS with Docker Desktop. Use disposable project data and
no personal profiles or account credentials. This checklist is an opt-in
maintainer/user acceptance exercise, not another startup helper required by the
feature. Do not mark a row passed without observing it.

## Initial build and safety gates

1. Build the current launcher from this source checkout (no release/publication).
   Use a disposable project `.pithos` with `toolchains: {}` and no `browser` key.
   Use Pi >= 0.84.4. Select browser access explicitly on each invocation.
2. `pithos build --browser` must build only images: no network, sidecar, gateway,
   Chrome or secret directory.
   Record local image IDs, native architecture, installed package versions and
   actual Chromium version without dumping container environment/configuration.
3. Launch `pithos --browser` (headless). Require sandbox/RPC readiness.
   Check owned sidecar mounts/flags **selectively**, not a full inspect/config dump:
   no workspace/home/Docker socket, no privileges/SYS_ADMIN, and no published
   ports at all. Effective sandbox readiness must have succeeded.
   In the dev container, verify `http://browser:3000/json` returns **404 with an
   empty body**, never endpoint metadata. Inspect listening sockets selectively:
   the native Playwright backend must be loopback-only; the bridge-facing listener
   is the owned gateway. Wrong capabilities and all browser-Origin upgrades must
   fail. Do not print a real capability to construct a test request.
4. Exit, then launch `pithos --browser=host` on a Mac with Google Chrome. A
   separate Chrome window must open with the dedicated profile
   (`~/.config/pithos/browser/profile`), not your everyday profile. Chrome must
   have no debugging port: CDP runs over `--remote-debugging-pipe` only. The
   bridge must listen on IPv4 loopback only, and the gateway must be published
   only on `127.0.0.1`. Bridge connections without the run token, or with any
   `Origin` header, must fail. Never paste the token from `client.json` into
   chat, CLI arguments, a URL, diagnostics or a screenshot.

If a gate fails, stop and fix the runtime/compatibility issue. Do not weaken the
sandbox, publish extra ports, switch to host networking, or proceed with public
websites before safety gates pass.

## Recall browser details in Pi

1. In a `pithos --browser=host` Pi run, type `/browser`. Require the message that
   Pi drives a separate Chrome window on this Mac, the dedicated profile path,
   and the note that sign-ins there persist across runs. Repeating the command
   must not start a model turn or add a conversation message. `/browser` with
   arguments must only print its usage line.
2. Exercise `/reload`, `/new`, `/resume` and `/fork` within the same Pithos run,
   then repeat `/browser`: details must still refer to the current invocation,
   not the resumed transcript. Check regular/fullscreen modes, narrow windows and
   long host paths. Repeat with the minimum supported Pi and default image version.
3. Repeat with `--tmux`. Explicit `--pi --no-extensions`/`--pi -ne` disables
   discovery, not this explicitly loaded command; `--pi --no-skills` must not
   prevent `/browser`. Browser-disabled launches and explicit shell commands
   must not automatically load the `/browser` extension.
4. In a headless Pi run, `/browser` must say there is no window to watch and
   suggest restarting with `pithos --browser=host`. It must not invent a
   profile path.
5. Run two headless invocations concurrently: each `/browser` reports its own
   run. Exit one, then confirm the other's `/browser` still works. While a host
   run is live, a second `pithos --browser=host` must be refused ("another
   Pithos run is using the host browser"). A later launch must report its own
   details; shutdown must remove the old per-run metadata along with existing
   owned state.

These UI checks do not grant exclusive browser control: pause Pi's browser actions
before intervening, as in the handoff below. Do not record bridge tokens or RPC
capabilities in test logs or screenshots.

## Pi → Chrome window → Pi local fixture

Launch `pithos --browser=host`. In the source checkout's dev container, ask Pi
(with ordinary bash permission) to start `/usr/bin/node browser/tests/local-app.mjs`
in the background, redirecting its non-sensitive logs to `/tmp`. For another
project, copy this small fixture into the disposable workspace first. It binds to
`0.0.0.0:3000` without publishing an app port to the Mac.

Ask Pi to:

1. Modify a harmless heading in the fixture source and restart that owned fixture.
2. `pithos-browser open`, then `goto http://pithos-app:3000`, then `snapshot`.
   The page must show up in Pi's tab in the dedicated Chrome window.
3. Use observed refs to fill **Shared note** and click **Increment**; re-snapshot
   and verify the changed text/count. Do not hard-code stale refs.
4. Pause browser actions and ask the user to change the note/click in that tab
   of the Chrome window.
5. Wait for explicit confirmation, take a fresh snapshot, and report the user's
   changes. Read a screenshot produced by
   `pithos-browser screenshot --filename=handoff.png` with Pi's image reader at
   `/tmp/pithos-browser/artifacts/handoff.png`.
6. Open a tab of your own in the same Chrome window, then ask Pi for
   `pithos-browser tab-list`. Your tab must not appear; only Pi's tab (and any
   popups it opened) may.
7. Only after safety/local checks, visit a benign external page such as
   `https://example.com`, verify its content, capture and read a screenshot.

Record observed screenshot paths/results, never secret-bearing setup images.
No uploads/downloads, personal accounts, real credentials or CAPTCHA bypass.

## Separate true-headless run

Exit Pithos and launch `pithos --browser=headless`, without changing `.pithos`.
Repeat the fixture and external-page observation (skip the manual handoff: there
is no window). As a regression guard against the removed interactive mode, verify
there is no published port and no Xvfb, Openbox, x11vnc or viewer listener.
Confirm Chromium is actually launched headless, rather than merely lacking a
display. Do not claim this from config alone.

## Lifecycle, cache and resource controls

- Normal exit and nonzero arbitrary commands preserve exit behavior and remove
  owned sidecar/network/config. `pithos run bash` and `--tmux` retain argument
  ordering with `pithos run --browser bash` and `pithos --browser --tmux`;
  test both default Pi and explicit shell commands.
- Interrupt/terminate during startup and during a running session: SIGINT → 130,
  SIGTERM → 143, with owned cleanup. Exercise sidecar crash/readiness failure.
- Force-kill one host launcher; next enabled launch reclaims only its stale
  labelled resources. A second live invocation must retain its browser/state.
- Run two invocations concurrently: distinct names/networks/ports/credentials,
  no shared browser state and no cross-cleanup. Do not record credential values.
- Reuse the same home with `pithos --browser` → unflagged `pithos` →
  `pithos --browser`. Disabled runs must have no owned skill bytes/config/service/
  client layer. The raw `.pithos` must stay unchanged. Empty discovery mountpoint
  directories alone are not active skills. Enabled/disabled launches must use their
  own immutable client image despite a concurrently retagged project alias.
- Test `pithos --browser --pi --no-skills` and native Pi resource disabling. No injected `--skill` may
  override them. Test existing `PITHOS_REPO/pi-config/skills` customizations and
  collisions/symlinks at `~/.agents/skills/pithos-browser` without overwriting data.
- Test `pithos --browser --no-build` with cached images, then a deliberately missing browser
  cache image (and separately a missing local base tag): fail without builds or
  bootstrap pulls. Exercise a cached-image removal race: no implicit pull by
  helper/dev containers. `help`, `version`, `info`, and
  `build --browser` must not start a sidecar, gateway or Chrome. Plain `build` must not
  prepare browser images, and `info` must label its browser-disabled assessment.
- Supply the obsolete top-level `browser` key, including `enabled: false`, and
  require a migration error before provisioning, with or without a CLI opt-in.
  Invalid modes and repeated browser flags must fail before configuration/Docker
  side effects. Do not claim these checks from help text alone.

Fake-Docker tests already cover parts of the ownership/rollback/lease/signal logic,
and loopback tests cover the RPC gateway and host bridge checks. They do not replace this
actual Docker/Desktop/Pi/UI matrix. Record remaining failures and image provenance
before describing the experimental alpha pair as verified.
