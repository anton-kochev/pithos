# Guild background runtime

Guild's background tools need three host capabilities that stock Pi does not have:
`pi-semantic-interrupt-v1`, `pi-atomic-owned-tools-v1` and `pi-parent-continuation-v1`.
This directory ships them as a compiled overlay for exact Pi versions. Pithos applies
it during the image build and picks the runtime at container start, so there is
nothing to activate by hand.

The overlay is the host proposal from `pithos-kit/proposals/pi-interrupt-hook`, ported
to each Pi release. `versions/<pi>/source.patch` is its TypeScript source against the
upstream tag.

Supported Pi versions: **1.5.0**, **1.5.2**, **1.6.0**, **1.7.0**, **1.10.0**, and **1.12.0**. Any other version runs stock Pi.

## How it runs

For a project that pins `pi.version` in `.pithos`, the generated Dockerfile does this
after `npm install` and the `scripts/pi-patches` loop:

1. Copies this directory to `/opt/pi-guild-runtime`.
2. Runs `apply.mjs`, which reads the installed version and looks for `versions/<version>/`.
3. Checks every file it will replace against `manifest.json`, then swaps in the 16 modules.
4. Starts the patched CLI with `--version`. If that fails it restores the original files.
5. Writes `/opt/pi-guild-runtime/status`, plus `active` or `refused`.

The image's `CMD` is `/usr/local/bin/pi-launch` (`scripts/pi-launch`). When `active` exists
it execs the unbundled `dist/cli.js` on `/usr/bin/node`. Otherwise it takes the normal Bun
route. Guild children reuse the Node binary and CLI path of their parent.

`dist/bundle/` is never touched, so the Bun route stays stock Pi.

Guild also has to be a version with the background code. npm's
`@pithos-kit/guild@0.10.0` does not have it, so a project pinning that gets the
capabilities but no background tools.

## Check what you got

```bash
pithos run -- cat /opt/pi-guild-runtime/status
```

| Status | Meaning |
| --- | --- |
| `active: Pi <version> ...` | The Guild runtime starts. |
| `unsupported: ...` | No overlay for this Pi version. Stock Pi runs, and each launch prints why. |
| `refused: ...` | An overlay exists but a check failed. Stock Pi runs, and each launch prints why. |

The stock rollback marker below also prints a line on each launch, so a stock start
always says why background tools are missing.

Projects with no `pi.version` use the base image's Pi. They skip this step and run stock.

## Roll back

Without a rebuild, from inside the container or from Pi's own shell. The marker lives
in the home volume, so it survives container recreation:

```bash
touch ~/.pi/agent/pithos-stock-runtime   # stock Pi on the next start
rm ~/.pi/agent/pithos-stock-runtime      # back to the Guild runtime
```

## Upgrading Pi

Changing `pi.version` to a release with no overlay is safe: the build reports
`unsupported` and the project runs stock Pi, with no background tools. To support it:

That holds only while every `scripts/pi-patches` script still applies to the new
release. A patch that can't find the code it edits stops the image build. That
happened on 1.8.0 when `_preparePrompt` changed shape, until the display patch gained
a variant for it. Run each patch with `PI_CODING_AGENT_DIR` on the unpacked tarball
before pinning a new release.

1. Merge the previous version's `source.patch` onto the new upstream tag and commit it.
   `git merge` beats `git apply` here. It leaves only real conflicts. Many patched
   modules are core Pi files, so expect conflicts on most releases.
2. Build the Pi package exactly as the image leaves it: unpack the npm tarball for the
   new version and run every `scripts/pi-patches` script on it with
   `PI_CODING_AGENT_DIR=<dir>`. Check it against a real image before trusting it: the
   manifest's `expected` hashes must match `/opt/pi-npm/...` in a project image.
3. Run `build-overlay.mjs` on the merged source:

   ```bash
   node scripts/pi-guild-runtime/build-overlay.mjs <patched-source> v<version> <installed-package> <typescript.js>
   ```

   Use TypeScript 5.x (5.9.3 reproduces the shipped overlays byte for byte). TypeScript 7
   has no JavaScript API. The builder fails if a prompt-template display edit no longer
   matches. That reconciliation lives in `displayEdits`; give an edit `variants` when the
   anchor differs between releases, make a variant `{ steps }` when a release spreads
   the same change over several places, and check older versions still rebuild unchanged.
4. Re-qualify before shipping:
   - Pi's own `coding-agent` suite on the merged source. Compare failures with stock
     Pi and with the previous version's patch. Test doubles that lack the runtime
     continuation methods fail on every patched version.
   - `pithos-kit`'s `tools/deployed-runtime-probe.ts` in a Linux project image, against
     the applied package and the new manifest: 16 continuation cases, idle question,
     and writer second request. Add the new manifest's exact hash to the probe and
     its worker without replacing the pins for earlier releases.
5. Rebuild Pithos. New overlay files change the image fingerprint on their own.

For 1.12.0, all 16 continuation cases, the idle question and the writer's second
request passed against the patched npm package on Linux (Node 24.24.0, Guild 0.19.0)
with no harness shims. It exercised the installed package, not a full project Docker
image, and Pi's own `coding-agent` Vitest suite was not rerun.

For 1.10.0, all 16 continuation cases, the idle question and the writer's second
request passed against the patched npm package (Node 24.19.0, Guild 0.18.0). This ran
on macOS with one local shim: the harness drops `__CF_USER_TEXT_ENCODING`, which macOS
adds to every child process. It exercised the installed package, not a Docker image.

Pi's `coding-agent` suite on the merged 1.10.0 source, after `npm run build` (macOS,
Node 24.19.0): stock had 3 failures. The overlay had those 3 plus 42 tests whose test
doubles lack the continuation methods, the patch's own fields, or the queue entries
the patch uses (`{ text, releaseInput }`, `promptInput`). With tolerant host calls,
37 of them pass; the other 5 fail on missing patch fields or queue shapes in the doubles.

Editing `scripts/pi-patches/` changes the hashes this overlay expects, so a patch edit
can turn a working build into `refused`. Rerun steps 2 and 3 for every supported version after any such edit.

`node --test scripts/pi-guild-runtime/apply.test.mjs` covers the guard logic and checks
the shipped overlays. CI also installs Pi 1.6.0, 1.7.0, 1.10.0 and 1.12.0 from npm, applies the image
patches and overlay in order, and runs these SDK checks:

- **Legacy SDK factories:** A factory that forwards `sessionManager` and `sessionStartEvent`
  but not the internal runtime gate is expected to run `/check` in the current session both
  before and after `newSession()`, without opening a parent continuation. After
  `requestContinuationShutdown()`, the test expects rejection without another handler call.
- **Prompt templates:** A queued `/greet Ada` keeps the slash command for display but
  sends the expanded template text to the model.
- **Restored tool selection:** When `prepareLoadout` withdraws an owned-tool lease, the test
  expects the owned tool to leave the active set and a different tool in the saved selection
  to become active when it registers later with deferred exposure. Explicitly deselecting
  the same restored tool instead leaves the late tool inactive. Deselecting a newly registered
  tool outside the saved selection still allows the late tool to become active.

Run these provider-free tests against the **applied** package for the matching release:

```sh
version=1.12.0  # or 1.6.0, 1.7.0, 1.10.0
PITHOS_TEST_PI_PACKAGE=/path/to/patched/pi-coding-agent \
  node --test "scripts/pi-guild-runtime/sdk-regressions-$version.mjs"
```
