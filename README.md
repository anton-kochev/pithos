# pithos

[![Release](https://github.com/anton-kochev/pithos/actions/workflows/release.yml/badge.svg)](https://github.com/anton-kochev/pithos/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/anton-kochev/pithos?color=blue)](https://github.com/anton-kochev/pithos/releases/latest)

Declarative Docker development containers.

Describe your project's toolchain in a `.pithos` YAML file; `pithos` builds a
reproducible container image and launches Pi with the toolchain ready to use.
Image rebuilds are skipped when the configuration and selected image inputs haven't changed.

## Installation

```sh
brew install anton-kochev/tap/pithos
```

Pre-built binaries are published only for Apple Silicon (`aarch64-apple-darwin`).
To build from source on other platforms:

```sh
cargo install --git https://github.com/anton-kochev/pithos
```

Requires a working Docker daemon at runtime. On Linux and macOS, container
launches also require the effective OS account's login home to exist, be
readable, be owned by that account, and not be writable by group or others.
Overriding `HOME` continues to select settings for features that use it, but
does not replace the login home used for host-wide worktree admission.

## Usage

Create a `.pithos` file at the root of your project:

```yaml
toolchains:
  node: "22.14.0"
  rust: "1.85.0"
extras:
  apt: [git, curl]
```

Then:

```sh
pithos                                      # build (if needed) and launch Pi
pithos --fork 01a0335e                      # pass Pi options through unchanged
pithos --model openai/gpt-4o -p "Review"    # Pi options and arguments
pithos --pi "Review this project"           # positional-first Pi arguments
pithos run bash                             # launch another container command
pithos build                                # build without launching
pithos info                                 # show project, fingerprint, image status
pithos clean                                # remove images (--all for tagged too)
pithos rebuild-base                         # rebuild base for dev iteration
pithos help                                 # full command reference
pithos version                              # print the pithos version
```

Pithos owns `--rebuild`, `--no-build`, `--tmux`, `--browser[=headless|host]`
(and the explicit broker grants below). Any other leading option
starts an opaque argument tail that is forwarded verbatim to Pi, so Pithos also
works with flags added by newer Pi versions or extensions. Put Pithos options
before Pi options. Use `--pi` when the Pi argument list starts with a positional,
`--`, or a Pithos-owned option name intended for Pi. When the first argument is a
flag, `run` is implied — `pithos --tmux` and `pithos run --tmux` are the same
command. Run `pithos help`
for the full reference.

### Base-image updates

Normal launches and `pithos build` (including broker mode) refresh the published
`ghcr.io/anton-kochev/pithos:base` before computing the project image fingerprint.
The pull has a 30-second deadline; on registry/network failure Pithos warns and
uses the cached base if available. Without a cached base, the pull must succeed
(or run `pithos rebuild-base` locally). Project builds do not pull again after
choosing the fingerprint.

`pithos rebuild-base` marks the image as local, so automatic refresh will not
replace it. Older local bases without registry digests are also preserved, as
are bases whose provenance cannot be determined. To return to published updates,
explicitly run `docker pull ghcr.io/anton-kochev/pithos:base`.
`--no-build` and read-only cache/info queries never refresh or bootstrap the base.

### Project path inside the container

**Breaking change:** the project is mounted inside the container at the same
absolute path it has on the host (for example `/Users/you/src/app`), and Pi
starts there. Earlier releases used `/workspace/<project>` (and `/workspace` for
broker runs). Same paths on both sides keep build outputs and caches that store
absolute paths usable from the host and from Pi, for example .NET `obj/`,
`bin/` and `MvcTestingAppManifest.json`. Error messages and stack traces from Pi
show paths you can open on the host as they are.

- Git inside the container trusts exactly that path (`safe.directory`), set at
  launch.
- A project at a path the container itself uses is refused with exit 2: `/`,
  `/home/pi` and anything under it, and ancestors of Pithos-owned container
  paths such as `/opt`, `/usr`, `/usr/local` or `/run`.
- Pi files sessions under the encoded working directory, so sessions started
  under `/workspace/<project>` stay in `.pi/sessions/--workspace-<project>--/`
  and `--resume` does not list them. Open one with
  `pithos --session .pi/sessions/--workspace-<project>--/<file>.jsonl`.
- After upgrading, clean build outputs once (for example `dotnet clean`) so no
  output built under the old path is reused.

### Environment files and secrets

**Breaking change:** Pithos no longer discovers or forwards the project's `.env`
into the container environment. This applies to Pi, explicit `pithos run`
commands, and `--tmux`; there is no replacement env-file option. Library callers
must also remove the former `RunEnvironment.env_file` field.

**This does not hide files:** the entire project directory is still mounted into
Pi's container. A `.env` left there remains readable by Pi, shell tools, extensions,
and applications that load dotenv files themselves. Ignore rules are not access
controls.

For the simplest secrets-separated workflow:

1. Keep real secret files outside **all** Pithos-mounted directories, with only
   non-secret examples such as `.env.example` in the checkout.
2. Restart Pithos after moving secrets; existing containers retain previously
   injected environment values. Check for copies in Git history, logs, and sessions.
3. Run secret-free tests inside Pithos. Manually start the real-secret application
   outside Pithos, loading its external secret file using the application's own
   mechanism. Review Pi's changes first and avoid hot-reloading unreviewed edits.
4. Let Pi use the app's normal API if needed, without exposing secrets through
   responses, shared logs, or debug/admin endpoints. Prefer scoped staging credentials.

If you previously used `.env` for Pi provider authentication, configure Pi's own
credentials separately (for supported providers, use `/login` inside Pi). Those
credentials remain accessible to code running in Pi's container; this change does
not isolate them. Exporting arbitrary variables on the host does not forward them
into the container. For explicit **non-secret** command configuration, use
`pithos run -- env NAME=value command`; see [diagnostics](TROUBLESHOOTING.md#9-enable-diagnostics).

This reduces accidental exposure, not disclosure by application code you later
execute with secrets. No files are automatically hidden or relocated.

### Private web search

With a broker-aware [`@pithos-kit/web`](https://github.com/anton-kochev/pithos-kit/tree/main/pithos.web)
installed, Pi has one `web_search` and one `web_fetch`. An ordinary Pithos Pi
launch sets up search automatically, as do `--broker=status` and
`--broker=workspace`. **You do not need either Docker broker flag for search.**
Use `pithos --pi` for explicit Pi arguments. Raw commands (`pithos run -- …`)
don't start a search broker. The launcher uses a Unix socket on native Linux
and a loopback listener reached through `host.docker.internal` on Docker
Desktop for macOS.

On the **host**, create the private directory and file. These commands preserve
existing contents:

```bash
mkdir -p -m 700 "$HOME/.config/pithos/web"
chmod 700 "$HOME/.config/pithos/web"
(umask 077; touch "$HOME/.config/pithos/web/.env")
chmod 600 "$HOME/.config/pithos/web/.env"
```

Open that `.env` in a **host editor**, not in Pi. Enter one provider and its key:

```dotenv
PITHOS_WEB_SEARCH_PROVIDER=keenable
KEENABLE_API_KEY=replace-with-your-keenable-key
```

For Brave use `PITHOS_WEB_SEARCH_PROVIDER=brave` and `BRAVE_SEARCH_API_KEY`
instead. Use literal `NAME=value` lines, without `export`, quotes, inline
comments, or shell expansion. Blank lines and `#` comments on their own lines
are allowed. Only the selected provider receives the query. A missing, rejected,
or exhausted key cannot switch search to another provider or to keyless Keenable.

Keep this directory and the installed Pithos binary outside **every** container
bind mount. Use only a trusted host directory for `PITHOS_REPO` overrides; its
`pi-config` bind sources must be outside the workspace. Don't make those source
paths, or the workspace's parent directory, writable from another container.
Pithos refuses workspace and custom binds that overlap its host control state
(including `.pithos-run-files` and the key directory), even without a key set.
Stop any older containers that can see those directories before adding a key.
Remove old key copies from the workspace or Pi's environment, and rotate keys
that were already exposed. Use a regular `.pithos` file in the project,
not a link to another host file. Restart Pithos once to pick up the configuration.
`/web-setup` checks whether the session can reach the host search broker without
calling the provider. It does not validate the key, quota, or provider uptime.
Changing providers or rotating the key takes effect on the next Pithos launch.

Pi receives a per-run token that lets it spend search quota, not the provider
key. The host closes that access when the run ends. `web_fetch` stays
credential-free and works even if search is unconfigured. Start Pithos with
`PI_OFFLINE=1` to disable both tools for the run. On ordinary launches, Pi's
`pithos --pi --offline` also disables both tools without issuing a search token.

The published `@pithos-kit/web@0.3.0` does not know about the host broker. Use a
Web build with host-search support; don't export your key into Pi to work around
the version mismatch.

### Per-project Node.js

Declare `node` under `toolchains` to select the Node.js runtime used by project
commands:

```yaml
toolchains:
  node: "22.14.0"
```

Exact `N.N.N` versions are recommended for reproducible builds. Numeric partial
versions are also supported: `"22"` and `"22.14"` resolve at image-build time
to the newest matching official release available for the container architecture.
Pithos downloads the
official Linux archive, verifies it against Node.js's `SHASUMS256.txt`, and
records the resolved version in the image's `dev.pithos.node-version` label.
Run `pithos build --rebuild` to re-resolve a partial version after a newer release.
The selected archive supplies `node` and that release's bundled npm tooling
(such as `npm`, `npx`, and, where included, `corepack`).

The base image's Node 24 remains installed separately for Pithos-owned package
maintenance. The configured project Node takes precedence for project commands,
while the default Pi session continues to run with Pithos's pinned Bun runtime.
Pithos does not inspect `.nvmrc`, `.node-version`, or `package.json`; `.pithos`
is authoritative.

### Browser access (experimental)

Browser access is **explicit for each invocation**, not a project default:

```sh
pithos --browser                 # headless Chromium in a sandboxed sidecar
pithos --browser=headless        # the same explicit headless selection
pithos --browser=host            # Pi drives a dedicated Chrome window on this Mac
pithos build --browser           # prepare client/sidecar images; no services
pithos --browser --no-build      # cache-only headless launch
pithos run --browser=host bash   # explicit command with browser access
```

Without a browser flag, runs and builds are browser-disabled. Inside Pi,
`/browser` shows which browser the run has, and `pithos-browser mode` tells Pi.

**Headless** starts an isolated Chromium sidecar with no display. First use
prepares its image; matching caches are reused.

**Host** (macOS with Docker Desktop, Google Chrome installed) opens a separate
Chrome window with its own persistent profile in
`~/.config/pithos/browser/profile`. Your everyday Chrome and its sign-ins are
untouched; sign in to what Pi needs in that window once and it sticks. Pithos
holds Chrome's control pipe itself, so no debugging port exists for other
processes or containers. Pi reaches it through a per-run, token-gated bridge
that:

- shows Pi only the tabs it opened, their popups and frames, never your tabs;
- refuses `file:` and other non-web URLs, downloads, file uploads and drops,
  permission grants, extensions and browser-wide sessions;
- routes `localhost`, `pithos-app` and `pithos-app-<hash>` into the run through
  a small locked-down gateway container, so `http://localhost:<port>` reaches an
  app Pi serves on `0.0.0.0` (as in headless mode). Other sites load from
  your Mac through a Pithos filter that refuses your Mac's own addresses:
  `127.0.0.1` and other loopback hosts, `0.0.0.0`, your Mac's network
  addresses, and public names that resolve to them (such as `localtest.me`).
  Your Mac's local services are out of reach, `host_access` ports included.

Pi can still act as you on any site signed in to that profile and change its
site data; treat those sign-ins accordingly. One run at a time may use the host
browser. Quitting the window is fine: the next browser command opens it again.
Exiting Pithos closes it. It works with `--broker` too.

**Migration:** interactive mode and its loopback viewer were removed;
`--browser=interactive` is refused. Use `--browser=host` to watch Pi work, or
`--browser` for headless. Remove any top-level `browser:` entry from `.pithos`, even if it
says `enabled: false`. It is now rejected with migration guidance. Put the browser
flag before Pi options or a container command; duplicate selections and invalid
modes are errors. Flags after `--pi`, `--`, or another opaque tail are not Pithos
options. No configuration files are automatically rewritten.

**Experimental, and the pinned CLI requires an alpha Playwright runtime.**
Startup fails closed if sandbox/readiness checks fail. Historical Apple Silicon
acceptance on Docker Desktop predates this CLI-only interface and is not
verification of the new invocation contract. See [`browser/README.md`](browser/README.md)
for security boundaries, library API migration, and setup, and
[`browser/VERIFICATION.md`](browser/VERIFICATION.md) for historical observed results.

### Managed broker (experimental)

`pithos --broker=workspace` lets Pi build and run the project's own services
and test them end to end, without any Docker access inside Pi. A host-side
broker runs every Docker operation for it:

```sh
pithos --broker=workspace   # Pi plus app tools and project services
pithos --broker=status      # Pi plus a read-only broker status endpoint only
pithos --broker=workspace --browser           # app tools plus headless browser
pithos --broker=status --browser=headless     # read-only broker plus headless browser
```

Ships in releases from v0.18.0. Verified on Docker Desktop for macOS; native
Linux is not verified yet.

- **Pi only.** A broker run launches Pi with its fixed command. `--tmux`,
  `--rebuild`, `--no-build`, Pi arguments and container commands are refused.
  `.pithos` must already exist. `pi.extensions` work as usual; add a browser
  flag explicitly to either broker grant.
  Workspace app/Postgres networking remains available without a browser.
  `pithos build --browser` prewarms legacy images, not broker identity-specific images.
- **App tools** (`--broker=workspace` only). Pi gets `pithos_app_build`,
  `pithos_app_run`, `pithos_app_status`, `pithos_app_logs` and
  `pithos_app_stop`:
  - they build an image from a workspace Dockerfile and run it as a locked-down
    container: fixed non-root user, read-only root, no capabilities, no
    published ports;
  - Pi and the browser reach it at `http://pithos-app-<hash>:<port>/`;
  - the launcher takes a private copy of the context before calling Docker.
    Keep the context small: the copy is capped at 1 GiB, 100,000 entries, and
    64 directory levels, before Docker applies `.dockerignore`. The selected
    Dockerfile and its ignore files are capped at 1 MiB each. Hard links, special files, and links
    with absolute targets or `..` are refused.
- **Services Pi runs itself.** Anything Pi starts inside its own container
  (for example `dotnet run --urls http://0.0.0.0:5000`) is reachable from the
  browser at `http://pithos-app:<port>/`, and at `http://localhost:<port>/`:
  the browser resolves `localhost` to Pi, so an app configured for its own
  localhost origins works unchanged. Every browser tab also has a virtual
  passkey authenticator, so passkey sign-in works within the session, and the
  browser does not announce automation, so Google sign-in accepts it. Pi can
  drive any account signed in there for the rest of the run.
- **Database** (`--broker=workspace` only):

  ```yaml
  postgres:
    version: "17.10" # exact major.minor; a major alone is refused
    database: app
    max_connections: 500 # optional, 20 to 1000; Postgres' default is 100;
                         # also raises the container's memory and process limits
  ```

  - The broker pulls the official `postgres:<version>` image, pins its exact
    ID and starts it before Pi as `pithos-postgres:5432`. It uses the same
    locked-down profile as the app tools.
  - Pi's environment gets `PITHOS_POSTGRES_HOST`, `_PORT`, `_USER`,
    `_PASSWORD`, `_DATABASE` and `_URL`. The password is new every run.
  - **The data lives in memory and is wiped when the session ends.**
  - A `postgres` block without `--broker=workspace` is refused.
- **Environment** (either broker grant). An `env` block adds variables to
  Pi's environment, so a project reads its database under its own names
  instead of Pithos's:

  ```yaml
  env:
    APP_TEST_DATABASE_URL: "${postgres.url}"
    ConnectionStrings__app: "Host=${postgres.host};Port=${postgres.port};Database=${postgres.database};Username=${postgres.user};Password=${postgres.password}"
    ASPNETCORE_URLS: "http://0.0.0.0:5080"
  ```

  - Values are quoted strings on one line. `${postgres.host}`, `.port`,
    `.user`, `.password`, `.database` and `.url` are filled in at start-up and
    need a `postgres` block; `$$` is a literal `$`. Any other `${...}` is
    refused.
  - Names are `[A-Za-z_][A-Za-z0-9_.-]*`. `PITHOS_*` and `GIT_CONFIG_*` are
    Pithos's own and refused. A name with `-` or `.` is not a shell
    identifier: Pi, bash and programs started from them pass it on, but
    `dash` (the image's `/bin/sh`) drops it.
  - Values go into the run's private env file, like the database password,
    never onto a command line. A plain `pithos` run with an `env` block is
    refused.
- **Cleanup.** Containers and the run's network are removed when Pi exits. The
  home volume `pithos-home-<project>` is shared with normal runs, one run at a
  time. If a run is killed, the next broker run clears its leftover home lock
  by itself, but only when no container still uses the volume.

### Clipboard screenshots

When `pithos` launches the container it starts a short-lived host clipboard bridge
and exposes it to Pi. Take a screenshot to your host clipboard, then press
`Ctrl+V` in Pi to paste it as an image attachment. The bridge is scoped to the
running container and protected by a random per-run token; only image data is
exposed. Linux hosts require `wl-paste` or `xclip`; macOS and Windows use built-in
clipboard tools.

### Host guard

Pi can't reach services on your machine. Without a guard, Docker Desktop for
macOS lets any container reach everything listening on your Mac through
`host.docker.internal` (or Docker Desktop's host IP), including services bound
only to `127.0.0.1`; on Linux, a container reaches every service bound to a
host address. Before Pi starts, Pithos loads firewall rules into the network
of each container that runs Pi's code or that Pi drives (Pi itself, the
headless browser, and the broker's apps and Postgres). They reject traffic to
your machine's addresses, except Pithos's own per-run services: clipboard, web
search, the broker and the host browser bridge. The rules are loaded by a
short-lived helper; nothing Pi runs can change them. If Pithos can't apply
the rules and prove a test port on your machine is unreachable, the run does
not start.

To let Pi, its headless browser and the broker's apps reach a service on your
machine, list its port in `.pithos`:

```yaml
host_access:
  ports: [5432] # e.g. Postgres on your Mac, at host.docker.internal:5432
```

Pithos prints the allowed ports at launch. The internet and other machines on
your network stay reachable. The guard needs `iptables` in the base image; a
normal launch refreshes the base and rebuilds the project image. Runs on other
platforms are not guarded. Verified on Docker Desktop for macOS; native Linux
is not verified yet.

### Observing the agent (`--tmux`)

`pithos --tmux` launches pi inside a named tmux session (`pithos`) in the
container. From a second terminal you can then attach and co-debug live:

```sh
docker exec -it pithos-<project>-<pid> tmux attach -t pithos
```

Pithos prints the exact command on launch. Detaching from the primary tmux
session ends the run; additional observers may attach and detach freely.
Docker's own detach shortcut is different. If it leaves a search-enabled
container running, Pithos waits in the primary terminal to keep search alive.
Stop Pi in the container to finish the run. The flag also wraps an
explicit command: `pithos --tmux -- bash` runs `bash` instead of Pi.

### Passing arguments to Pi

Pi sessions default to the host project's `.pi/sessions/` through the existing
workspace mount. Pi retains its working-directory subdirectories;
transcripts are not necessarily directly inside `.pi/sessions`. They survive
container removal. Pi's full CLI is available through Pithos:

```sh
pithos --continue                         # most recent project session
pithos --resume                           # interactive session picker
pithos --session 01a0335e                 # use a session by path or partial UUID
pithos --fork 01a0335e                    # fork a session
pithos --provider openai --model gpt-4o   # any other built-in Pi options
pithos --plan                             # extension-provided options also work
pithos --pi "Review this repository"      # positional-first Pi arguments
```

Pithos does not maintain its own list of Pi flags or validate their values; the
Pi version running inside the container does. Once a Pi option is encountered,
every remaining argument is passed through unchanged. This allows options to be
combined with prompts, for example `pithos --continue "Pick up the refactor"`.
Place `--rebuild`, `--no-build`, and `--tmux` before the first Pi option.

### Confirmed Git commits

Pithos includes `/commit` and the `create_commit` tool for interactive Pi
sessions, with or without Guild or the broker. Use `/commit [instructions]`
to prepare a Conventional Commit from the intended changes. Pi shows the
complete message and staged file list for one approval before committing.
Declining leaves the staged changes intact. The ordinary Git workflow keeps
partial staging, unrelated edits and normal hooks.

This currently supports ordinary local repositories only. Linked worktrees
with external Git metadata are not supported for commits yet. Pithos does
not add host Git permission to the broker grant.

The workflow uses Pi's normal extension, skill and tool selection. To read
its usage without starting a commit, run `/commit --help` or
`/skill:conventional-commit --help`.

**Upgrading from Guild or Atlas's commit workflow:** Guild 0.16.0 still
provides the old workflow. Upgrade to a Guild release without commit
resources, or remove Guild. Upgrade, remove or disable any older Atlas
version that still provides them. Update
`.pithos` pins and any separately selected legacy resources before restarting
with the new Pithos build. Old and new workflow owners are not supported
together. The new workflow is bundled in the project image; allow Pithos to
rebuild it rather than using `--no-build` on an older image.

### Linked-worktree trust (preparation only)

From the primary checkout, in an interactive host terminal:

```sh
pithos worktree trust    # review and record repository-wide permission
pithos worktree untrust  # revoke saved permission
```

Trust is off by default. Ordinary launches neither record permission nor prompt
for it. The trust prompt identifies the primary repository and its shared Git
directory. The planned permission covers writable Git access for normal Pi
sessions in current and future registered worktrees. Processes in those
sessions could change shared branches, hooks and configuration outside `/commit`.

**Recording permission does not enable linked-worktree commits in this build.**
Neither production launcher uses it yet. Revoking permission removes the saved
record; it does not remove mounts from an already-created container. Activation
will require a separate qualified upgrade and fresh enrollment.

### Pi preferences

Pithos sets UI defaults only when it creates the Pi settings file in the
project’s home volume. After that, Pi manages them: `/settings` choices survive
restarts and image rebuilds, and Pithos won’t restore a UI preference you clear.

You don’t need a `.pi/settings.json` in your repo to save these choices. If your
trusted project already sets a preference there, it takes precedence.

### Session storage and migration

Only the default session root is host-backed. Credentials, settings, installed
extensions, and other home state remain in `pithos-home-<project>`. Both plain
and broker launches use the same working-directory subdirectory of
`.pi/sessions/` for project storage. In an ordinary launch, Pithos sets
`PI_CODING_AGENT_SESSION_DIR`; an explicit `--session-dir` still overrides it.
To let Pi use its `sessionDir` setting instead, select volume storage below.

Older broker launches may have stored transcripts directly in `.pi/sessions/`.
Pithos leaves those files in place. To see them in the session picker, stop
other runs of the session and use an ordinary launch with the old directory:

```sh
pithos --session-dir .pi/sessions --resume
```

The default picker looks in the working-directory subdirectory. In the old
store, switch the picker to All if the recorded working directory differs.
You can also open an old transcript directly with
`pithos --session .pi/sessions/<file>.jsonl` without importing a duplicate.

Sessions may contain sensitive source, prompts, command output, and secrets.
Pithos creates `.pi/sessions/.gitignore` (`*` and `!.gitignore`) but never overwrites
custom content; a conflicting safeguard causes an actionable startup error.
Git ignores do not protect already tracked files, forced adds, cloud sync, IDE
indexing, or backups. Review existing tracked transcripts. Teams can additionally
add `/.pi/sessions/` to the root `.gitignore`; do not ignore all of `.pi/`.

To keep the legacy volume-backed default session root:

```yaml
sessions:
  storage: volume # project is the default when sessions is omitted
```

Changing modes does not copy history. Existing volume sessions stay in the
volume, but aren't selected in project mode. After building the project image, stop all source and
destination session writers and explicitly import history:

```sh
pithos sessions migrate
pithos sessions migrate --merge # occupied destination; skip existing files
```

Migration requires Docker, a valid `.pithos`, an existing project image, and the
legacy volume. It copies only the session tree, with a read-only source mount,
and never deletes the volume or overwrites files. Completed files remain after
an interrupted import; retry with `--merge`. Switching back to volume mode does
not copy new host sessions back. `pithos info` shows the selected default storage.

Legacy volumes are keyed by sanitized basename: same-named checkouts may have
mixed history. Review imported data before sharing. New host-backed sessions are
separate per checkout; other home state still shares the existing volume naming.
Moving files does not rewrite Pi's encoded cwd or embedded paths, so renaming a
checkout can require explicitly selecting old sessions.

Host directories are created with restrictive Unix permissions. The container's
UID/GID `501:20` must also be able to write there; Pithos never loosens permissions
or silently falls back to volume storage. Use volume mode if host ownership,
SELinux, Docker Desktop sharing, network filesystems, or sync software makes the
bind unsuitable. `pithos clean` remains image-only and does not delete sessions.

## Pithos Kit

[`pithos-kit`](https://github.com/anton-kochev/pithos-kit) is the companion
collection of Pi packages for Pithos. Its independently versioned packages add
features such as prompt polishing, interactive question answering, task
tracking, command safeguards, architecture agents, and additional skills. See
the [Pithos Kit package catalog](https://github.com/anton-kochev/pithos-kit#packages)
for the complete list.

Pithos Kit is optional: no Pithos Kit package is installed by default. Add the
packages you want under `pi.extensions` in `.pithos`, using exact versions:

```yaml
toolchains:
  rust: "1.85.0"
pi:
  version: "1.6.0"
  extensions:
    "@pithos-kit/atlas": "npm:0.11.2"
    "@pithos-kit/squiggle": "npm:0.7.0"
    "@pithos-kit/telos": "npm:0.7.0"
```

Restart Pithos after editing `.pithos`; it reconciles the declared packages
when the container starts. Third-party Pi packages use the same `pi.extensions`
mapping.

[`@pithos-kit/atlas`](https://github.com/anton-kochev/pithos-kit/tree/main/pithos.atlas)
provides the `/pithos` package catalog, compatibility checks, and configuration
UI. To use it, declare Atlas as shown above, restart Pithos, and run
`/pithos config` inside Pi to manage the other Pithos Kit packages.

## Troubleshooting

For Pi stalls, silent print-mode runs, session recovery, and Pithos Kit
extension diagnostics, see [`TROUBLESHOOTING.md`](TROUBLESHOOTING.md).

- **"host guard: … base image predates the Pithos host guard"**: the base image
  has no `iptables`. Launch without `--no-build` to refresh the published base,
  or run `pithos rebuild-base` from the Pithos source tree.
- **Pi can't reach a service on your machine** (a database or API on
  `host.docker.internal`): the [host guard](#host-guard) blocks it. List its
  port under `host_access.ports` in `.pithos`.

## What's in the container

The base image bundles Node 24 for Pithos infrastructure and the Pi coding agent,
but no Pi packages. A project's `toolchains.node` declaration overrides the
project-facing Node runtime without removing that infrastructure installation.
Pi and Bun are pinned by the `PI_VERSION` and `BUN_VERSION` build arguments in
`Dockerfile.base` so the same commit always produces the same runtimes. To read
the versions from an image:

```sh
docker inspect \
  --format 'Pi {{index .Config.Labels "dev.pithos.pi-version"}}, Bun {{index .Config.Labels "dev.pithos.bun-version"}}' \
  ghcr.io/anton-kochev/pithos:base
```

Stock Pi uses Bun's native worker-thread support, available in the bundled
Bun 1.4.5. If an older base lacks that support, the project build stops with
an error. Refresh the published base or run `pithos rebuild-base` for a local
base.

Guild background delegation needs a patched Pi. When `.pithos` pins Pi 1.5.0,
1.5.2, 1.6.0, or 1.7.0, the image build applies the Guild runtime and Pi runs on the
base image's Node instead of Bun. Any other version runs stock Pi, and each start
prints why background tools are off. To fall back to stock Pi without a rebuild,
create
`~/.pi/agent/pithos-stock-runtime` inside the container. See
[scripts/pi-guild-runtime](scripts/pi-guild-runtime/README.md).

Project packages are installed from `pi.extensions` when the container starts.
The mapping accepts exact `npm:<version>` pins or `git:<url>#<ref>` specs;
undeclared npm packages are removed from the project's persistent volume.

If you need GitHub access (`gh`, git push over HTTPS) inside the container, run
`bootstrap.sh` with explicit non-secret identity variables:

```sh
pithos run -- env GIT_USER_NAME="Your Name" GIT_USER_EMAIL="you@example.com" bootstrap.sh
```

It sets your git identity and walks through the `gh auth login` device flow. The
token persists in the project's named volume and is accessible inside Pi's
container, so this is a one-time step per project.

**Network reach.** Pi's container reaches the internet and other machines on
your network. The [host guard](#host-guard) blocks services on your own
machine, except Pithos's per-run services (each behind a per-run token) and
ports you list in `host_access`. With `--browser=host`, Chrome runs on your
Mac; a Pithos filter keeps it off your Mac's own services (see
[Browser access](#browser-access-experimental)).
