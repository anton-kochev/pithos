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

Requires a working Docker daemon at runtime.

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
pithos --pi --fork 01a0335e                 # pass Pi options through unchanged
pithos --pi --model openai/gpt-4o -p "Review"  # Pi options and arguments
pithos --pi "Review this project"           # Pi prompt
pithos run bash                             # launch another container command
pithos build                                # build without launching
pithos info                                 # show project, fingerprint, image status
pithos clean                                # remove images (--all for tagged too)
pithos rebuild-base                         # rebuild base for dev iteration
pithos help                                 # full command reference
pithos version                              # print the pithos version
```

Pithos owns `--rebuild`, `--no-build`, `--tmux`, `--clone`, and `--browser[=headless|host]`.
Pi options must come after `--pi`: everything after it is forwarded verbatim to
Pi, so Pithos also works with flags added by newer Pi versions or extensions.
Any other option before `--pi` is rejected as an unknown flag (exit 2). Put
Pithos options first, for example `pithos --tmux --pi --continue`. When the first argument is a
flag, `run` is implied — `pithos --tmux` and `pithos run --tmux` are the same
command. Run `pithos help`
for the full reference.

### Base-image updates

Normal launches and `pithos build` refresh the published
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
the since-removed broker mode). Same paths on both sides keep build outputs
and caches that store absolute paths usable from the host and from Pi, for
example .NET `obj/`, `bin/` and `MvcTestingAppManifest.json`. Error messages and stack traces from Pi
show paths you can open on the host as they are.

- Git inside the container trusts exactly that path (`safe.directory`), set at
  launch.
- A project at a path the container itself uses is refused with exit 2: `/`,
  `/home/pi` and anything under it, and ancestors of Pithos-owned container
  paths such as `/opt`, `/usr`, `/usr/local` or `/run`.
- Pi files sessions under the encoded working directory, so sessions started
  under `/workspace/<project>` stay in `.pi/sessions/--workspace-<project>--/`
  and `--resume` does not list them. Open one with
  `pithos --pi --session .pi/sessions/--workspace-<project>--/<file>.jsonl`.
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
launch sets up search automatically. Use `pithos --pi` for explicit Pi
arguments. Raw commands (`pithos run -- …`) don't start a search broker. The launcher uses a Unix socket on native Linux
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

### GitHub broker

Without it, `gh auth login` stores a GitHub token in the project's volume,
where Pi can read it and use it for anything the token allows. With the broker,
the token stays on your Mac. git and `gh` in the container talk to a per-run
proxy on the host. It adds the token to each request itself and enforces a
small policy. Pi only gets a per-run proxy token that stops working when the run
ends. macOS (Docker Desktop) only for now; on Linux, Pithos says the broker is
unavailable and GitHub works as before.

**Setup.** Create a dedicated
[fine-grained token](https://github.com/settings/personal-access-tokens/new)
with access to **only the repositories Pi should work on**, and these
repository permissions: **Contents**, **Pull requests** and **Issues**:
read and write; **Metadata**: read. Give it **no Workflows** permission, so Pi
can't change GitHub Actions: the broker doesn't look inside pushed commits and
relies on GitHub for that. Pithos accepts only fine-grained tokens
(`github_pat_…`), not classic ones. On the **host**, create the private file:

```bash
mkdir -p -m 700 "$HOME/.config/pithos/github"
chmod 700 "$HOME/.config/pithos/github"
(umask 077; touch "$HOME/.config/pithos/github/.env")
chmod 600 "$HOME/.config/pithos/github/.env"
```

Open it in a host editor and add one line, `GITHUB_TOKEN=github_pat_…`. The
same rules as the web search `.env` apply: literal `NAME=value`, no quotes, and
the directory stays outside every container bind mount. The next Pithos launch
(Pi or `pithos run -- …`) prints `» github: …` when the broker is on.

**What Pi may do**, on top of what the token itself allows:

- **git:** fetch anything; push only to branches matching
  `github.push_branches` in `.pithos` (default `pithos-clone-*`, the
  [`--clone`](#isolated-clones-and-parallel-agents---clone) branches).
  Force-pushes to those branches are allowed. Deleting branches, pushing
  tags, signed pushes and Git LFS are refused. Git
  prints the reason next to each refused ref. SSH-style remotes
  (`git@github.com:…`) are rewritten to HTTPS for the run.
- **REST API:** all reads. Writes only to create and edit pull requests and
  issues, comment, review, request reviewers, and set labels and assignees.
- **GraphQL:** all queries. Only the mutations `gh` uses for the same pull
  request and issue work. Merging (including auto-merge), updating a branch,
  changing files or refs through the API, and repository settings are refused
  everywhere.
- Release and archive downloads (`codeload.github.com`,
  `objects.githubusercontent.com`) pass through untouched, without the token.
  Every other host is refused by the proxy (Pi's own internet access is
  unchanged).

```yaml
github:
  push_branches: ["pithos-clone-*", "agent/*"]  # names, or prefixes ending in *
```

`push_branches: []` allows no pushes at all.

**What it doesn't stop.** Pi can still do anything the policy allows with your
token during the run: open noisy pull requests, comment, or push junk to its
own branches. Protect `main` with a branch ruleset on GitHub as the real
backstop. Only git and the `gh` binary use the broker: tools that call the
GitHub API directly (for example, `curl` or an SDK) don't get the token.

When the broker is on, startup deletes old tokens from the project volume
(`~/.config/gh/hosts.yml`, `~/.git-credentials`). Deleting the file doesn't
revoke the token: revoke old ones on GitHub.

### LLM broker

Without it, Pi stores OAuth credentials (`openai`, `openai-codex`,
`google-ai-ultra`) and Anthropic API keys in `~/.pi/agent/auth.json` inside each
project's volume, where any command in the container can read and exfiltrate the
access tokens, refresh tokens, API keys, and Google's DPoP private key. With the broker, the real
credentials stay on your Mac under `~/.config/pithos/llm/auth.json` (`0700`
directory, `0600` file, outside every container bind mount). The container holds
only synthetic placeholder entries (year-2100 expiry, no real tokens or DPoP
key), and Pi reaches the configured LLM APIs through a per-run host HTTPS proxy
that refreshes expired tokens on the Mac behind a file lock and injects the real
credentials upstream.

macOS (Docker Desktop) only for now; on Linux, Pithos says the broker is
unavailable and Pi uses the project volume as before. Without
`~/.config/pithos/llm/auth.json`, behavior is unchanged.

**Setup.** If you have already logged in inside a Pithos project, import those
credentials to your Mac:

```bash
pithos auth import --from-project                        # read from pithos-home-<project> (base image only)
pithos auth import --from-project --provider openai      # import one specific provider
pithos auth import [path] [--provider <name>] [--yes]    # import from a local file (~/.pi/agent/auth.json by default)
pithos auth import --provider anthropic                  # import the Anthropic API key from Pi on your Mac

pithos auth status                                       # check stored providers and expiry (never prints tokens)
pithos auth logout <provider>                            # remove one provider from host storage
```

By default, `pithos auth import` selects only new or changed supported entries
(or only the providers named with `--provider`), prints each token's non-secret
account identity (email / `accountId`, public DPoP key thumbprint for Google AI
Ultra, or the last four characters of an Anthropic API key), warns loudly if a provider's identity changed from the entry already
stored on your Mac, and asks for confirmation before writing
`~/.config/pithos/llm/auth.json` (pass `--yes` for non-interactive scripts).
When importing `google-ai-ultra`, it also reads Pi's public Google Desktop OAuth
client ID and secret from `client-identity.js` (`--network none --read-only`),
trying the current project image (`pithos:<project>`) first and falling back to
the base image, prints which image they came from, and stores them on the host
alongside the `google-ai-ultra` entry (they never enter the container). If
`pithos auth status` or a refresh reports missing Google client config, re-run
`pithos auth import`.

Supported providers: `openai`, `openai-codex`, `google-ai-ultra`, and
`anthropic` (API keys only, stored as literal keys). On the next `pithos` start, startup removes only the brokered providers' real entries
from the project volume's `~/.pi/agent/auth.json` (and legacy `oauth.json`),
merges placeholder entries, preserves any unbrokered providers, and reminds you
to revoke old tokens if they were exposed. If you later disable the broker
(with `pithos auth logout` or by removing `~/.config/pithos/llm/auth.json`),
project volumes still contain those placeholder entries until you run `/login`
inside Pi or restore host credentials; container startup prints a warning when
placeholders remain while the broker is off.

**Anthropic API keys:** once imported, the key applies to every project.

- All calls to `api.anthropic.com` from any container use it, even from a tool
  or app that sends its own key.
- Claude Pro/Max logins are not brokered. If a project's volume holds one, the
  next start replaces it with the placeholder, so that project moves from your
  subscription to paid API usage. To go back, run `pithos auth logout anthropic`,
  restart, and run `/login` inside Pi.
- API keys don't refresh. If Anthropic rejects one, import a new key; running
  containers pick it up after the next rejected request.
- A key scoped to your whole organization needs an `anthropic-workspace-id`
  header, which Pi must send. A key scoped to one workspace doesn't.

**Re-login flow** (for example when Google AI Ultra's 7-day grant expires):

1. Run `/login` inside Pi.
2. Immediately run `pithos auth import --from-project --provider <provider>` on
   your Mac and verify the printed account identity before confirming
   (placeholders and unchanged entries for other providers are skipped, so
   existing host logins stay intact).
3. Restart `pithos` so startup cleanup retires the volume copy.

**Account-swap risk on `--from-project`:** because `--from-project` reads from
the Pi-writable project volume, a prompt-injected Pi could overwrite
`~/.pi/agent/auth.json` right after `/login` with an attacker's own tokens so
future prompts and code would go to the attacker's account. Always check the
printed email / `accountId` (or re-login from a fresh session) before confirming
an import, and prefer `--provider <name>` so only the provider you just logged
into can change. The import helper always runs the trusted base image, never
the project image.

**What Pi may do:**

- The exact inference endpoints for configured providers receive host
  credentials: `POST api.openai.com/v1/responses`,
  `POST chatgpt.com/backend-api/codex/responses`,
  `POST generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota`,
  and `POST api.anthropic.com/v1/messages`.
  Two read-only usage endpoints do too, so quota meters such as
  `@pithos-kit/context-bar` work: `GET chatgpt.com/backend-api/wham/usage` and
  `GET generativelanguage.googleapis.com/v1alpha:getUsagePerUserQuota`. Code in
  the container can therefore read the account's usage responses.
  All other paths and methods on those hosts are refused (`403`).
- OpenAI Codex WebSocket upgrades (`Upgrade: websocket`) are answered locally
  with `426` so Pi falls back immediately to zstd-compressed SSE.
- Other `:443` HTTPS traffic (such as `pi.dev` model catalog refreshes, `/login`
  token exchanges, and package registries from Pi's `bash` tool) is
  blind-tunneled without TLS interception or secrets, only after verifying every
  resolved IP is public (private, loopback, link-local, and metadata ranges stay
  blocked, matching `host_guard`), under a separate 256-connection cap so
  package installs cannot starve LLM calls.

**Trade-offs and caveats:**

- **Brief volume exposure on `/login`:** running `/login` inside Pi writes real
  tokens into the project volume until the next `pithos` start retires them. Run
  `pithos auth import --from-project` and restart right after `/login`.
- **Live-run calls:** while a run is live, code in the container can still make
  model calls through the per-run proxy using your subscription or API key—it
  just cannot read or steal the tokens, keys, or DPoP key (same trade-off as the GitHub broker).
- **Pi upgrade coupling:** the broker mirrors Pi's OAuth client identities and
  refresh flows for `openai`, `openai-codex`, and `google-ai-ultra`, so a Pi
  upgrade that changes those contracts can break host-side refresh until Pithos
  is updated.
- **Proxy URL userinfo and non-443 HTTPS in `bash` tools:** `pi-launch` sets
  `HTTPS_PROXY=http://pithos:<token>@host.docker.internal:<port>` for Pi, which
  Pi's `bash` tool inherits (`git` and `gh` override it for GitHub, and
  `NO_PROXY` bypasses loopback/`host.docker.internal`). Because the proxy only
  tunnels port `443`, HTTPS requests to **non-443 ports** from Pi's `bash` tool
  get `403` from the broker instead of connecting directly. Likewise, if a CLI
  tool inside `bash` rejects userinfo in `HTTPS_PROXY`, bypass the proxy for
  that non-LLM command with `env -u HTTPS_PROXY -u https_proxy <command>`.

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

The base image's Node 26 remains installed separately for Pithos-owned package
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
- routes `localhost` and `pithos-app` into the run through
  a small locked-down gateway container, so `http://localhost:<port>` reaches an
  app Pi serves on `0.0.0.0` (as in headless mode). Other sites load from
  your Mac through a Pithos filter that refuses your Mac's own addresses:
  `127.0.0.1` and other loopback hosts, `0.0.0.0`, your Mac's network
  addresses, and public names that resolve to them (such as `localtest.me`).
  Your Mac's local services are out of reach, `host_access` ports included.

Pi can still act as you on any site signed in to that profile and change its
site data; treat those sign-ins accordingly. One run at a time may use the host
browser. Quitting the window is fine: the next browser command opens it again.
Exiting Pithos closes it.

**Migration:** interactive mode and its loopback viewer were removed;
`--browser=interactive` is no longer accepted. Use `--browser=host` to watch Pi
work, or `--browser` for headless. Remove any top-level `browser:` entry from `.pithos`, even if it
says `enabled: false`. It is now rejected with migration guidance. Put the browser
flag before `--pi` or a container command; duplicate selections and invalid
modes are errors. Flags after `--pi`, `--`, or a container command are not Pithos
options. No configuration files are automatically rewritten.

**Experimental, and the pinned CLI requires an alpha Playwright runtime.**
Startup fails closed if sandbox/readiness checks fail. Historical Apple Silicon
acceptance on Docker Desktop predates this CLI-only interface and is not
verification of the new invocation contract. See [`browser/README.md`](browser/README.md)
for security boundaries, library API migration, and setup, and
[`browser/VERIFICATION.md`](browser/VERIFICATION.md) for historical observed results.

### Removed: managed broker mode

**Breaking change:** the experimental managed broker mode is gone.
`--broker=status` and `--broker=workspace` are now rejected as unknown flags,
and the app tools (`pithos_app_build` and friends) and the per-run Postgres
service went with them. The `.pithos` keys `postgres:` and `env:` only ever
worked in broker mode; a launch with either is now refused. Delete the block.
See [ADR 0005](docs/adr/0005-remove-managed-broker.md).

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
of each container that runs Pi's code or that Pi drives (Pi itself and the
headless browser). They reject traffic to your machine's addresses, except
Pithos's own per-run services: clipboard, web search and the host browser
bridge. The rules are loaded by a short-lived helper; nothing Pi runs can change them. If Pithos can't apply
the rules and prove a test port on your machine is unreachable, the run does
not start.

To let Pi and its headless browser reach a service on your machine, list its port in `.pithos`:

```yaml
host_access:
  ports: [5432] # e.g. Postgres on your Mac, at host.docker.internal:5432
```

Pithos prints the allowed ports at launch. The public internet stays reachable,
while private LAN (RFC 1918), link-local, and cloud metadata (`169.254.169.254`)
ranges are blocked (keeping runtime-discovered DNS, `host_access` ports, and
dedicated `--browser` peer subnets working). The guard needs `iptables` in the
base image; a normal launch refreshes the base and rebuilds the project image.
Runs on other platforms are not guarded. Verified on Docker Desktop for macOS;
native Linux is not verified yet. For the comparison with other Pi isolation
options and the planned hardening roadmap, see
[ADR 0007](docs/adr/0007-isolation-strategy-and-alternatives.md).

### Outbound egress allowlist (opt-in)

By default, Pi's container can reach the public internet. To restrict outbound
traffic to an explicit domain allowlist (macOS with Docker Desktop), add an
`egress:` block to `.pithos`:

```yaml
egress:
  defaults: true # optional, default: true
  allow:
    - "docs.rs"
    - "*.example.com"
```

When `egress:` is absent, behavior is unchanged. When present:

- **Firewall & DNS:** `host_guard` switches `OUTPUT` to deny-by-default
  (`DROP` with fast TCP-reset/`REJECT`), blocks all outbound DNS (including
  Docker's embedded `127.0.0.11` resolver), and pins `host.docker.internal` in
  `/etc/hosts` so Pithos's host proxy and bridges still resolve without DNS.
- **Host `CONNECT` proxy (port `443` only):** Pithos exports `HTTPS_PROXY`,
  `https_proxy`, `NO_PROXY`, and `no_proxy` into the container (leaving
  `HTTP_PROXY` unset so local plain-HTTP services stay untouched). The proxy
  does no TLS interception: it checks the requested `CONNECT` domain against
  the allowlist, resolves it on your Mac, refuses any non-public IP, and
  tunnels `:443`. Raw IP targets, non-443 ports, and plain-HTTP proxy requests
  are refused.
- **Wildcards & defaults:** `*.example.com` matches subdomains
  (`a.example.com`, `a.b.example.com`) and **not** bare `example.com`. With
  `defaults: true` (the default), Pithos automatically allows `pi.dev`,
  `pypi.org`, `files.pythonhosted.org`, and the registries for your declared
  `.pithos` toolchains (`crates.io` / `index.crates.io` / `static.crates.io`,
  `registry.npmjs.org` for `node` or `npm:` `pi.extensions`, `api.nuget.org`,
  and `proxy.golang.org` / `sum.golang.org`). Set `defaults: false` to allow
  only `egress.allow`.
  - Extensions installed with `git:` in `pi.extensions` need their Git host
    added to `egress.allow` by hand (unless routed through the GitHub broker).
  - Go's occasional `storage.googleapis.com` module redirect is intentionally
    not in `defaults` because it hosts arbitrary multi-tenant buckets; add it
    to `egress.allow` only if needed.
- **Broker coexistence:** When the [LLM broker](#llm-broker) is active, it
  enforces `egress.allow` on its blind-tunnel branch (one proxy port, no
  bypass) and automatically allows your configured providers' `/login` hosts
  (`auth.openai.com` / `oauth2.googleapis.com`). When the
  [GitHub broker](#github-broker) is active, `github.com` and `api.github.com`
  are force-blocked on the egress path so `git` and `gh` stay the only path;
  token-free download hosts (`codeload.github.com`,
  `objects.githubusercontent.com`) follow `egress.allow` normally.
- **Tamper protection & visibility:** Pithos reads `.pithos` on the host before
  starting the container, mounts it read-only inside the container (in both
  normal and `--clone` runs), and prints your custom `egress.allow` entries at
  launch. `pithos info` also shows the project's egress mode.
- **Denied-hosts log:** Denials are appended live to a private host-only file
  under `~/.pithos-run-files/run-.../egress-denied.log` (path printed at
  startup). That file is live-only and **removed at exit**; a deduplicated
  summary of blocked hosts prints to stderr when the run finishes.

**Caveats:**

- **macOS only (fail-closed on Linux):** If `.pithos` configures `egress:`,
  launching on Linux fails closed with an error instead of silently running
  unrestricted.
- **`--browser` not yet supported with `egress:`:** Combining `--browser`
  (`headless` or `host`) with `egress:` exits with code `2`.
- **Rebuild cost on allowlist edits:** `.pithos` is part of the image
  fingerprint, so editing `egress.allow` triggers a BuildKit cache-hit rebuild
  (about 5 s total including launch on a toolchain-free project).
- **Standalone Node scripts & `web_fetch`:** Pi itself honors `HTTPS_PROXY`,
  but standalone Node 26 scripts using built-in `fetch` ignore `HTTPS_PROXY`
  unless `NODE_USE_ENV_PROXY=1` is set (left unset by default because Node 22
  prints an experimental warning). Pithos also sets
  `PITHOS_EGRESS_STATUS=ready` in the container. `@pithos-kit/web` releases
  after 0.4.0 read it and send `web_fetch` through the host proxy, so it works
  for allowed `https://` hosts; 0.4.0 and older resolve DNS directly and fail
  closed. `web_search` runs on the host and is not limited by `egress.allow`.
  The clipboard bridge keeps working.
- **Threat-model limits:** See
  [ADR 0010](docs/adr/0010-opt-in-egress-allowlist.md) for what egress
  filtering does not stop (including exfiltration through allowed hosts or
  `.pithos` changes committed to Git and later merged on the host).

### Isolated clones and parallel agents (`--clone`)

`pithos --clone` runs Pi in its own per-run Git clone inside a labeled Docker
volume (`pithos-clone-<project>-<id>`) on a unique branch
(`pithos-clone-<id>`), instead of mounting your host checkout read-write. This
lets you run several Pithos agents on the same project in parallel without them
stepping on each other's working tree, and keeps your host checkout untouched
(including `.git/hooks`, `Makefile`, and `package.json`).

- **What goes into the clone:** a short-lived `--network none` init helper
  clones from a read-only mount of your checkout at its current `HEAD` commit
  and exits before Pi starts (so Pi never mounts the host checkout or primary
  `.git`). Uncommitted changes in your host checkout are **not** in the clone,
  and gitignored/untracked files (`.env`, `node_modules`, `.pi/extensions`,
  `.pithos`) are not copied. Pithos still reads `.pithos` on the host to pick
  the image and extensions.
- **Linked Git worktrees:** `--clone` supports linked worktrees that you have
  trusted with `pithos worktree trust` (run once from the primary checkout);
  the primary `.git` is mounted read-only during clone init only. Untrusted
  linked worktrees are refused with exit 2.
- **Getting work back on exit:** when the container exits, an isolated
  `--network none` export helper writes any new commits to
  `~/.pithos-clones/<project>/<id>/commits.bundle` and any uncommitted changes
  (staged, unstaged, and untracked files, respecting `.gitignore`) to
  `~/.pithos-clones/<project>/<id>/uncommitted.patch`, then prints exact
  `git fetch` / `git switch` / `git apply` commands and removes the clone
  volume. If export fails (or the run crashes before exit), the labeled clone
  volume is kept so no work is lost. Note: repo-local Git clean-filter drivers
  (`.git/config` + `.gitattributes`) can run code during patch export, confined
  to the `--network none`, capability-less export container that can only write
  its own export folder.
- **Pushing from a clone:** if your checkout's `origin` is a GitHub remote,
  the clone's `origin` points to the same repository over HTTPS, so with the
  [GitHub broker](#github-broker) Pi can push its `pithos-clone-<id>` branch
  and open a pull request. Otherwise the clone has no remote.
- **Cleaning leftovers:** `pithos clean` finds unused leftover clone volumes
  (skipping volumes attached to live runs), exports each one to
  `~/.pithos-clones/<project>/<id>/` first, reports what was written, and only
  offers to delete volumes whose export succeeded.
- **Sessions and `--continue` / `--resume`:** host `.pi/sessions/` stays
  read-write at `/run/pithos-sessions`, so session transcripts stay with the
  project without polluting the clone's working tree. Fresh `--clone` Pi runs
  automatically pass `--name clone-<id>` (unless you pass `--name`,
  `--continue`, `--resume`, `--session`, `--fork`, `--no-session`, `--help`,
  or `--version`) so parallel runs are easy to tell apart in `/resume`. Using
  `--continue` or `--resume` in `--clone` mode resumes the **conversation**
  only; the working tree is always a fresh clone from `HEAD`. Reattaching to an
  old clone volume is out of scope.
- **Parallel OAuth refreshes:** parallel runs on the same project share
  `pithos-home-<project>`. With the [LLM broker](#llm-broker) enabled,
  host-side OAuth refreshes are serialized behind a lockfile so parallel runs do
  not race on rotating refresh tokens. Without the LLM broker, concurrent Pi
  refreshes writing `~/.pi/agent/auth.json` inside the volume can still race.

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
pithos --pi --continue                    # most recent project session
pithos --pi --resume                      # interactive session picker
pithos --pi --session 01a0335e            # use a session by path or partial UUID
pithos --pi --fork 01a0335e               # fork a session
pithos --pi --provider openai --model gpt-4o  # any other built-in Pi options
pithos --pi --plan                        # extension-provided options also work
pithos --pi "Review this repository"      # Pi prompt
pithos --tmux --pi --continue             # Pithos options go before --pi
```

Pithos does not maintain its own list of Pi flags or validate their values; the
Pi version running inside the container does. Everything after `--pi` is passed
through unchanged, even names Pithos itself uses (`pithos --pi --rebuild` hands
`--rebuild` to Pi). This allows options to be combined with prompts, for example
`pithos --pi --continue "Pick up the refactor"`. Place `--rebuild`, `--no-build`,
`--tmux`, and `--browser` before `--pi`; a Pi option without `--pi` in front is
rejected as an unknown flag.

### Confirmed Git commits

Pithos includes `/commit` and the `create_commit` tool for interactive Pi
sessions, with or without Guild. Use `/commit [instructions]`
to prepare a Conventional Commit from the intended changes. Pi shows the
complete message and staged file list for one approval before committing.
Declining leaves the staged changes intact. The ordinary Git workflow keeps
partial staging, unrelated edits and normal hooks.

This works in ordinary repositories out of the box. Linked worktrees keep
their Git metadata in the primary checkout's `.git`, outside the mounted
workspace, so they need a one-time opt-in from the primary checkout:

```sh
pithos worktree trust    # allow shared Git for this repository's worktrees
pithos worktree untrust  # revoke it for future launches
```

After that, `pithos` launched from any registered linked worktree mounts the
primary's `.git` read-write, and `/commit` commits straight to that worktree's
branch. This applies to the Pi launcher only, not to raw commands. Pi
sessions in those worktrees can change any branch, hook or config in the
shared `.git`, not only through `/commit`. Keep the repository,
its `.git` and the worktree paths in place while sessions run: Pithos checks
them before launch but does not guard against them moving later. See
[ADR 0004](docs/adr/0004-opt-in-shared-git-for-linked-worktrees.md).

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

### Pi preferences

Pithos sets UI defaults only when it creates the Pi settings file in the
project’s home volume. After that, Pi manages them: `/settings` choices survive
restarts and image rebuilds, and Pithos won’t restore a UI preference you clear.

You don’t need a `.pi/settings.json` in your repo to save these choices. If your
trusted project already sets a preference there, it takes precedence.

### Your own rules for Pi

Put your personal instructions for Pi, such as tone and writing style, in Pi's
global `~/.pi/agent/AGENTS.md` on the host. Pithos mounts that same file
read-only into every project, so plain Pi and Pithos follow the same rules and
edits apply on the next launch without a rebuild. Without the file, Pi gets only the image's neutral working rules.

### Session storage and migration

Only the default session root is host-backed. Credentials, settings, installed
extensions, and other home state remain in `pithos-home-<project>`. In an
ordinary launch, Pithos sets `PI_CODING_AGENT_SESSION_DIR` for project storage.
`--session-dir` still overrides it. To let Pi use its `sessionDir` setting
instead, select volume storage below.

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
bind unsuitable. `pithos clean` removes images and leftover clone volumes and
does not delete sessions.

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

The base image bundles Node 26 for Pithos infrastructure and the Pi coding agent,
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

With a `toolchains.rust` declaration, the toolchain is installed read-only under
`/opt/cargo` and `/opt/rustup`, while `CARGO_HOME` is `/home/pi/.cargo` in the
project volume. Downloaded crates and `cargo install` tools persist there.

The base image also ships `gitleaks`. This repository uses it in
`.githooks/pre-commit` to block commits that add secrets; enable the hook once
per clone with `git config core.hooksPath .githooks` (on macOS, first
`brew install gitleaks`). It does not cover `--clone` runs, which commit in a
fresh clone without that setting, or branches that predate `.githooks/`.

Stock Pi uses Bun's native worker-thread support, available in the bundled
Bun 1.4.5. If an older base lacks that support, the project build stops with
an error. Refresh the published base or run `pithos rebuild-base` for a local
base.

Guild background delegation needs a patched Pi. When `.pithos` pins Pi 1.5.0,
1.5.2, 1.6.0, 1.7.0, 1.10.0, or 1.12.0, the image build applies the Guild runtime and Pi runs on the
base image's Node instead of Bun. Any other version runs stock Pi, and each start
prints why background tools are off. To fall back to stock Pi without a rebuild,
create
`~/.pi/agent/pithos-stock-runtime` inside the container. See
[scripts/pi-guild-runtime](scripts/pi-guild-runtime/README.md).

Project packages are installed from `pi.extensions` when the container starts.
The mapping accepts exact `npm:<version>` pins or `git:<url>#<ref>` specs;
undeclared npm packages are removed from the project's persistent volume.

For GitHub access (`gh`, git push over HTTPS) prefer the
[GitHub broker](#github-broker): it keeps the token on your Mac. Without it, run
`bootstrap.sh` with explicit non-secret identity variables:

```sh
pithos run -- env GIT_USER_NAME="Your Name" GIT_USER_EMAIL="you@example.com" bootstrap.sh
```

It sets your git identity and walks through the `gh auth login` device flow. The
token persists in the project's named volume and is accessible inside Pi's
container, so this is a one-time step per project.

**Network reach.** Pi's container reaches the public internet. The
[host guard](#host-guard) blocks services on your own machine as well as
private LAN (RFC 1918), link-local, and cloud metadata ranges, except
runtime-discovered DNS, Pithos's per-run services (each behind a per-run
token), dedicated `--browser` peer subnets, and ports you list in
`host_access`. With `--browser=host`, Chrome runs on your Mac; a Pithos filter
keeps it off your Mac's own services (see
[Browser access](#browser-access-experimental)).
