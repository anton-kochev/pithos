# Optional browser access

**Experimental implementation.** The launcher, client, sidecar, host bridge and skill
are wired together. Historical Apple Silicon Docker Desktop results are recorded
in [`VERIFICATION.md`](VERIFICATION.md); they predate CLI-only browser opt-in.
The updated [`MACOS-ACCEPTANCE.md`](MACOS-ACCEPTANCE.md) instructions must be rerun
for this interface. Offline and fake-Docker tests are no substitute for actual
runtime acceptance on your own machine.
The pinned Playwright CLI currently requires an **alpha** runtime. Review the
[compatibility/provenance record](runtime/PROVENANCE.md) before enabling it.

- [Enable](#enable-for-this-invocation)
- [Migration](#migration-from-project-configuration)
- [Host mode](#host-mode-a-dedicated-chrome-on-the-mac)
- [Applications, CLI and screenshots](#local-applications-cli-and-screenshots)
- [Isolation, lifecycle and troubleshooting](#isolation-lifecycle-and-troubleshooting)
- [Verification](#verification-and-remaining-acceptance)

## Enable for this invocation

Keep `.pithos` browser-free (a minimal project uses `toolchains: {}`), then choose:

```sh
pithos --browser                 # headless (the bare flag's default)
pithos --browser=headless        # true headless Chromium sidecar
pithos --browser=host            # a dedicated Chrome window on this Mac
pithos build --browser           # prewarm client and sidecar images only
pithos --browser --no-build      # launch from existing caches without fetching
pithos run --browser bash        # explicit command with the same browser environment
pithos --broker=workspace --browser          # managed Pi and app tools (headless)
pithos --broker=status --browser=headless    # managed Pi and read-only broker
```

First use builds the optional client layer and pinned sidecar image; subsequent
launches reuse matching caches. Headless and host modes share the client layer,
while browser-disabled client images have separate fingerprints. No host
Node/Python or pithos-kit package is needed. Selection is never persisted, and
cannot change browser availability inside an already-running Pi session.

- No browser flag: disabled. No browser build/download, client layer, skill,
  browser-specific network, secret, sidecar, or gateway. Broker workspace runs still
  have the independent network needed for app tools and Postgres.
- Only the three spellings above are accepted. Invalid equals-values and repeated
  selections are errors, even if both selections specify the same mode. Modes are
  not space-separated arguments: `pithos --browser headless` launches a command
  named `headless` with a headless browser.
- Put Pithos options first. `--pi`, `--`, a positional command, or an unowned
  leading option starts an opaque tail. For example, `pithos --pi --browser=headless`
  forwards the token to Pi without enabling a Pithos browser.
- `pithos build --browser[=headless|host]` prepares enabled images but starts
  no network, credentials, sidecar, gateway or Chrome. Plain `pithos build` is disabled.
  This prewarms legacy images, not the broker's identity-specific Pi/sidecar caches.
- `pithos --browser[=headless|host] --no-build` is cache-only for base,
  project, and sidecar images: missing assets fail with exit 4 without fetching.
  Prepare them with a flagged build, such as `pithos build --browser=headless`.
  Enabled helpers/dev containers use `--pull=never` to fail closed on cache races.
  Pi's `--offline`/`PI_OFFLINE` are not provisioning controls or an OS browser
  firewall; Pi arguments continue to be forwarded opaquely.
- `help`/`version` do not inspect or provision browser assets. `info` assesses the
  browser-disabled image and retains project-tag inspection, not live state or a
  configured future mode. It accepts no browser flags.
- Explicit commands and `--tmux` require the browser flag too; their command
  arguments remain unchanged. A sidecar failure ends the owned dev run with an
  error rather than silently continuing browserless. Broker launches retain their
  Pi-only restrictions and do not accept `--tmux`, `--rebuild`, `--no-build`, or
  Pi/container arguments.

## Migration from project configuration

Remove any top-level `browser:` entry from `.pithos`, including disabled, empty,
null, or malformed settings. Its presence is rejected with an actionable migration
error even when a browser CLI flag is supplied. Pithos never rewrites the file.
Use an explicit flag for every run or build that needs browser access.

For Rust library consumers, `config::BrowserConfig` and `config::browser_config`
have been removed; mode now lives at `browser::BrowserMode`. Runtime selection is
`browser::BrowserSelection`, whose `client_layer()` projects to the mode-independent
`browser::BrowserClientLayer`. `BrowserRun::start` now takes a `BrowserMode` rather
than a YAML configuration value. The existing Dockerfile/managed image APIs remain
default-disabled wrappers; explicit `*_with_browser` variants select the client
layer. Validated broker inputs offer a consuming `with_browser(selection)` builder
before startup, not a toggle on a running coordinator.

## Host mode: a dedicated Chrome on the Mac

`--browser=host` needs macOS, Docker Desktop and Google Chrome in
`/Applications` or `~/Applications`, and works with `--broker` as well as legacy
launches. It is refused on other platforms. Interactive mode (Xvfb, VNC and the loopback viewer) was
removed; `--browser=interactive` is refused with migration guidance.

What runs:

- **Chrome**, launched by Pithos with `--user-data-dir=~/.config/pithos/browser/profile`
  and `--remote-debugging-pipe`. CDP exists only on fds 3 and 4, held by the
  Pithos process: there is no debugging port for other processes or containers.
  The profile persists across runs; a lock admits one run at a time. Chrome exits
  when its pipe closes, including when Pithos is killed. If the human quits it,
  the next browser command starts it again.
- **The bridge**, a WebSocket on an ephemeral IPv4 loopback port reached from the
  dev container as `ws://host.docker.internal:<port>/cdp`. It requires the run's
  bearer token, refuses any `Origin` header and admits one client at a time.
  `client.json` carries the endpoint and token; the token admits a client to
  this bridge, not to Chrome or any website.
- **The gateway**, a locked-down container from the dev image (`--read-only`,
  no capabilities, 128 MiB) on the run network, published only on
  `127.0.0.1`. The gateway maps `localhost` and `[::1]` to the dev
  container and passes `pithos-app` and `pithos-app-<hash>`; it refuses
  everything else, including `127.0.0.1` and `*.localhost`.
- **The egress filter**, a SOCKS5 proxy inside Pithos on an ephemeral loopback
  port (`src/browser/host/egress.rs`). Chrome sends every connection there,
  loopback included, with the host name unresolved. Dotless and loopback hosts
  go to the gateway. Any other name is resolved by Pithos and connected only to
  addresses that are not the Mac's own (loopback, `0.0.0.0`, the Mac's
  interface addresses, read per connection), so a public name that resolves to
  `127.0.0.1` is refused. WebRTC is kept off non-proxied UDP. A refused or
  unanswered connection shows as `ERR_SOCKS_CONNECTION_FAILED`.

What the bridge enforces (`browser/host/cdp-policy.json`, `src/browser/host/`):

- Pi sees only tabs it created, their popups, and frames and workers inside
  them. The human's tabs are hidden; when Chrome attaches to one the bridge lets
  it run and detaches. A tab announced before its create reply is held until the
  reply decides.
- Page-scoped CDP domains pass; `Browser` and `Target` pass only listed methods.
  Refused: non-web URLs (`file:`, `chrome:`, `view-source:`, `javascript:`),
  file inputs and dropped files, permission grants, extensions, installed apps,
  browser contexts, browser-wide and non-flattened sessions. Without a
  `sessionId` a command reaches the whole browser, so there only the listed
  `Browser` and `Target` methods and Playwright's cookie calls pass, and only
  `Browser` events come back. Downloads are set to `deny` at start and every
  later setting is rewritten to `deny`.
- `Browser.close` ends the client, not Chrome. On disconnect the bridge stops
  auto-attach and detaches every session, so no tab waits for a debugger.

Not enforced: Pi can act as the human on any site signed in to that profile,
read or clear that profile's cookies and site data, and use the Mac's network.
Use the profile for sign-ins you are content to let Pi use.

## Local applications, CLI and screenshots

Start an app **inside the dev container**, bound to `0.0.0.0:<port>`. Chromium
reaches it at `http://pithos-app:<port>` over the run's dedicated Docker network,
and at `http://localhost:<port>` too: the browser resolves `localhost` to the dev
container. So an app configured for its own `localhost` origins (CORS, OAuth
redirects, WebAuthn) works unchanged, and `localhost` stays a secure context.
`127.0.0.1` is still the sidecar itself. Do not publish the app to the Mac just
for this connection. The bridge permits Internet and other services on that
network; it is not comprehensive egress/SSRF filtering. Like Pi's container,
the sidecar cannot reach your machine's own services, except ports listed in
`host_access` (see "Host guard" in the top-level README).

Every tab has a virtual passkey authenticator. It verifies the user without a
prompt, a passkey created in one tab is available in the others, and all of them
vanish when the session ends. Your own passkeys stay on your devices and are not
reachable from the sidecar; register a new one in the session instead.

The browser does not announce automation (`navigator.webdriver` is false), so
sign-in pages such as Google's accept it. Whatever account you sign in to there
is a session Pi can drive for the rest of the run; use a test account if that
matters.

Legacy launches discover the owned `browser-automation` skill automatically using
native `~/.agents/skills` discovery. Pi >= **0.84.4** is required; its discovery/opt-out
implementation was inspected in the versioned npm source. The legacy launcher never
injects `--skill` and never seeds browser skill bytes into persistent homes.
Broker launches retain their separate explicit, read-only skill mount and fixed
`--skill /run/pithos-browser/skills/browser-automation` launch argument.
`--no-skills` and native resource controls remain authoritative. The stable mount
`~/.agents/skills/pithos-browser` must be empty; collisions/symlink ancestors are
rejected instead of replacing user content. Existing `PITHOS_REPO/pi-config/skills`
mounts live at a separate location. Empty structural mount directories can remain
in reused homes, but no browser skill bytes or connection config are left there.

```sh
pithos-browser open
pithos-browser goto http://pithos-app:3000
pithos-browser snapshot
pithos-browser click e4
pithos-browser snapshot
pithos-browser screenshot --filename=page.png
```

Pi reads `/tmp/pithos-browser/artifacts/page.png` with its image-reading tool.
Artifacts travel through Playwright, not through a workspace mount into Chromium.
They are ephemeral; authorized copies must be made before Pithos exits. Never
claim screenshot/visual success without reading the resulting image.

`pithos-browser help` lists the intentionally small wrapper command set. The client
uses `/usr/bin/node`, independently of project Node, a fixed owned CLI session,
private per-container config/home/cache/logs, bounded output/timeouts, and token
redaction. It does not accept launch/config/session overrides, install browsers,
import state, expose raw `run-code`, or run global kill/close operations. A failed
remote connection has no local browser fallback. If the client is killed or its
output limit is exceeded, its daemon action may still be running: partial output
is discarded and the private command lock is retained. Restart Pithos before
further commands; do not remove locks or assume the previous action had no effect.
These are supported-workflow
safeguards, **not a hard sandbox against arbitrary authorized bash**.

## Isolation, lifecycle and troubleshooting

One invocation owns one labelled sidecar, network, dev container and private host
lease directory under `~/.pithos-browser-runs/`. Secrets are regular mode-0600 files
in a mode-0700 directory and are mounted read-only only where needed. Sidecar
mounts contain no workspace, Pi home, personal profile or Docker socket. Chromium
runs as non-root 501:20 with all Docker capabilities dropped, no-new-privileges,
a reviewed-source seccomp profile, 512 MiB shm, and bounded memory/process limits.
Like the existing launcher, host bind permissions must work with UID 501:20; no
permission relaxation or fallback is performed.

RPC port 3000 is an owned gateway: every HTTP request (including `/json`) is
rejected, and WebSocket upgrades require the run capability and no Origin header.
The native Playwright server is loopback-only on an ephemeral port with a fixed,
non-secret internal path. Its unauthenticated discovery route cannot disclose the
external gateway capability. This separation matters: a secret path on the native
server alone is not authentication when `/json` reveals that path.

Startup must pass effective Chromium sandbox diagnostics through the gateway,
rejection of a wrong RPC capability and blocked discovery. Health checks also probe the required HTTP
listeners rather than relying only on a stale readiness marker.
Failures are reported with a curated stage, never raw capability-bearing errors.
Do not retry with `--no-sandbox`, privileged mode, SYS_ADMIN, or host networking.

Normal exit, startup rollback and explicit SIGINT/SIGTERM cleanup recheck ownership
labels and full resource IDs together, then remove by ID rather than by a name
that could have been reassigned. Malformed identity responses retain the recovery
record instead of attempting deletion. Short-lived compatibility/home/skill helpers also have
ownership labels and bounded control calls; they serially reuse the reserved dev
name before the actual dev container starts, so interrupted helpers are covered
by the same rollback and stale recovery. File locks keep concurrent invocations from reaping live
runs. After force-kill or an unavailable daemon, the next **enabled** launch retries
stale owned records; disabled launches do not create or operate browser resources.
Docker control calls time out after eight seconds, so an unavailable engine can
make cleanup take several such intervals. Keep the lease records if cleanup fails;
restore Docker and retry rather than deleting arbitrary similarly named containers.
No automatic state import, real-account persistence or upload/download workflow is
provided. `pithos clean` retains its existing image-only behavior; browser cache
images use their own `pithos-browser:<asset-hash>` repository and are not published.

Troubleshooting:

- **Pi compatibility:** update `pi.version` to >= 0.84.4 and rebuild.
- **Skill mount collision:** move existing content yourself; Pithos will not erase it.
- **Sandbox/display readiness:** inspect the image/runtime using the maintainer
  probes and Docker Desktop smoke checklist. Never dump secret config or weaken
  sandboxing to bypass the gate. Missing OS libraries and unsupported namespace
  restrictions are failures, not reasons to run browserless.
- **Stale CLI command lock:** restart the invocation rather than killing arbitrary
  CLI daemons. Concurrent commands in one run are rejected, not raced.
- **No app connection:** verify app bind address and `app:<port>`; avoid host networking.

## Verification and remaining acceptance

Run `cargo test --locked -- --test-threads=1`,
`cargo clippy --locked --all-targets -- -D warnings`, and `cargo fmt --check`.
This environment needs a writable `CARGO_HOME` (for example `/tmp/pithos-cargo`).
From `browser/`, run `npm ci --ignore-scripts --no-audit --no-fund` then `npm test`.
Run `python3 tests/browser_skill_mount_test.py` for the home-mount filesystem
checks. Tests use fake Docker/loopback services, never public accounts. The earlier isolated
[compatibility probe](compatibility/README.md) remains reproducible separately.

Implemented tests cover parsing/default-off emission, packaging, mode/argv/mount
contracts, Pi-version checks, cache-only misses, rollback, stale recovery,
concurrent leases, ownership mismatches, SIGINT/SIGTERM cleanup, wrapper restrictions and
redaction, and effective-sandbox diagnostic parsing. Host mode adds the CDP
policy and its coverage of every method the pinned Playwright sends, tab
ownership in the relay, the bridge against a fake Chrome on the same pipe
protocol (token, Origin, one client, relaunch, close), the profile lock, and the
gateway's routing.

Host mode was exercised end to end on Apple Silicon with Docker Desktop and
Chrome 158: Pi's `pithos-browser` opened its own tab, loaded a public site
and a container app at `http://localhost:5000`, was refused
`file:`, took a screenshot, and Chrome closed with the run. After the egress
filter was added (2026-12-01), a public site and the dev app still loaded, and
`localtest.me`, `127.0.0.1`, `[::1]`, `0.0.0.0`, `*.localhost` and the Mac's
LAN address were refused (see [`VERIFICATION.md`](VERIFICATION.md)).

See [`VERIFICATION.md`](VERIFICATION.md) for exact results and the observed
parallel-test `ETXTBSY` failure (the affected test passes individually/serially).

**Historical acceptance (before CLI-only opt-in, and before interactive mode was removed):** the earlier version of
[`MACOS-ACCEPTANCE.md`](MACOS-ACCEPTANCE.md) was exercised on Apple Silicon macOS
with Docker Desktop — image build, Chromium
sandbox verification, remote handshake and actions, screenshot delivery, the
interactive handoff and viewer reconnection, an external page, true-headless
process inspection, the browser and skill opt-outs, and the Docker sidecar-crash,
signal, force-kill and concurrency cases. [`VERIFICATION.md`](VERIFICATION.md)
records the results and marks which parts are operator-reported rather than
observed.

**Still unexecuted for the CLI-only interface:** the updated acceptance guide and
the additional cases in [`SMOKE.md`](SMOKE.md) —
customization collisions, symlink refusal, and further cache and
resource-control scenarios. Do not infer those from the unit tests.

Historical verification includes two CLI tests that require an installed Docker
executable and failed in a Docker-less environment. Those historical results and
previous review limitations are retained in `VERIFICATION.md`; they are not evidence
for this interface change. No version bump, release, tag, or publication is part
of this change.
