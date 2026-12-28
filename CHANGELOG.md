# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A list of common Pithos errors and their fixes. It ships in the base image and
  Pi knows where to find it, so you can ask Pi about a Pithos error.

## [0.43.0] - 2026-12-25

### Added

- Guild background delegation now works when you pin `pi.version` to `"1.12.0"`
  in `.pithos`.

## [0.42.0] - 2026-12-24

### Added

- Opt-in deny-by-default outbound egress allowlist (macOS): add an `egress:`
  block (`defaults: true|false`, `allow: [...]`) in `.pithos` to restrict
  container outbound traffic to allowlisted `:443` domains through a host
  `CONNECT` proxy while blocking all other direct outbound connections and DNS.
  Includes automatic registry defaults for declared toolchains (`crates.io`,
  `registry.npmjs.org`, `api.nuget.org`, `proxy.golang.org` / `sum.golang.org`,
  PyPI, `pi.dev`), single-port sharing with the LLM broker (auto-allowing
  configured providers' `/login` hosts), a live host-only denied-hosts log
  (removed at exit) plus exit summary, an `egress:` line in `pithos info`, and
  a `PITHOS_EGRESS_STATUS=ready` marker in the container so tools such as
  `@pithos-kit/web`'s `web_fetch` can route through the host proxy.
  Off by default; fails closed on Linux and refuses `--browser` + `egress:`
  combinations in v1.
- The LLM broker now supports Anthropic API keys (macOS). Run
  `pithos auth import --provider anthropic` once to use the key from Pi on your
  Mac in every project; containers only see a placeholder. The key then applies
  to all `api.anthropic.com` calls from containers, and replaces any Claude
  Pro/Max login stored in a project, which moves that project to paid API usage.

### Changed

- The base image and headless browser sidecar now bundle Node 26 LTS instead of
  Node 24. Projects without a `toolchains.node` declaration now use Node 26 by
  default; declare `toolchains.node: "24"` in `.pithos` if a project still
  needs Node 24.

### Security

- With `egress:` enabled, `.pithos` is mounted read-only inside the container
  (in both normal and `--clone` runs), custom allowed hosts are printed on
  every startup, `github.com` and `api.github.com` are force-blocked on the
  egress path when the GitHub broker is active, and non-public IP resolutions
  at the tunnel stage are refused and logged.

## [0.41.1] - 2026-12-22

### Added

- The base image now includes `gitleaks`, so a project's pre-commit hook can
  scan Pi's commits for secrets inside the container.

### Fixed

- Quota meters (such as `@pithos-kit/context-bar`) showed "usage unavailable"
  behind the LLM broker. It now forwards the two read-only usage endpoints for
  OpenAI Codex and Google AI Ultra.
- Host LLM proxy errors now reach Pi whole when the request is large. Before,
  a rejected request with a big prompt showed `Response body length does not
  match content-length header` in place of the real message, such as the hint
  to sign in again after a failed token refresh.
- Rust projects: `cargo` can now download crates inside the container.
  `CARGO_HOME` moved from the read-only `/opt/cargo` to `/home/pi/.cargo` in the
  project volume, so the crate cache also survives restarts, and tools from
  `cargo install` are on `PATH`. The next launch picks this up with the
  refreshed base image; run `pithos rebuild-base` if you use a local base.

## [0.41.0] - 2026-12-19

### Added

- Host-held LLM credential broker (macOS): with OAuth logins imported via
  `pithos auth import [path | --from-project]`, Pi's `openai`, `openai-codex`,
  and `google-ai-ultra` credentials stay on your Mac under
  `~/.config/pithos/llm/auth.json`. A per-run host HTTPS proxy refreshes
  expiring tokens behind a file lock (including Google AI Ultra DPoP signing,
  eliminating parallel `--clone` refresh races), injects real credentials only
  on exact inference endpoints, streams SSE responses, returns `426` on Codex
  WebSocket upgrades for automatic SSE fallback, and blind-tunnels other public
  `:443` traffic under a separate 256-connection cap.
- `pithos auth import [path | --from-project] [--provider <name>] [--yes]`,
  `pithos auth status`, and `pithos auth logout <provider>` to manage host-held
  LLM credentials (displaying account identities and asking for confirmation
  before importing, and reading project volumes via the trusted base image),
  plus host LLM credential status in `pithos info`.

### Security

- With the LLM broker on, container startup strips real OAuth credentials for
  brokered providers from `~/.pi/agent/auth.json` (and legacy `oauth.json`) in
  the project volume, installs synthetic placeholders (preserving unbrokered
  providers), and reminds you to revoke exposed tokens.

## [0.40.0] - 2026-12-19

### Added

- `pithos --clone` runs Pi in a per-run isolated Git clone on its own branch
  (`pithos-clone-<id>`) so multiple agents can work on the same project in
  parallel without modifying the host checkout. Supports trusted linked
  worktrees, keeps `.pi/sessions/` host-backed with automatic `clone-<id>`
  session names, exports commits (`commits.bundle`) and uncommitted/untracked
  changes (`uncommitted.patch`) to `~/.pithos-clones/<project>/<id>/` on exit,
  and teaches `pithos clean` to export leftover clone volumes before offering
  deletion.
- GitHub broker (macOS): with `GITHUB_TOKEN` in
  `~/.config/pithos/github/.env`, git and `gh` in the container reach GitHub
  through a per-run host proxy that adds the token itself, so it never enters
  the container. The broker lets Pi fetch, push only to `github.push_branches`
  (default `pithos-clone-*`), and create and edit pull requests and issues;
  merging, branch deletion, tags, contents and settings writes are refused.
  `--clone` runs keep the source's GitHub `origin` (over HTTPS) so Pi can push
  its clone branch.

### Fixed

- `--clone` now works with SHA-256 repositories. It used to refuse their
  64-digit commit IDs and built its export bundle as SHA-1.
- Concurrent `pithos` launches on the same project now serialize startup
  seeding and extension reconciliation with a lockfile and write
  `~/.pi/agent/settings.json` atomically, preventing startup races on the
  shared project home volume.

### Security

- With the GitHub broker on, container startup deletes old GitHub tokens
  (`~/.config/gh/hosts.yml`, `~/.git-credentials`) from the project volume and
  reminds you to revoke them.
- Main Pi containers now launch with `--cap-drop=ALL` and
  `--security-opt=no-new-privileges`.
- The host guard now also blocks RFC 1918 private LAN ranges, link-local
  addresses, and cloud metadata (`169.254.169.254`), while keeping
  runtime-discovered DNS, Pithos per-run bridges, `host_access` ports, and
  dedicated `--browser` peer subnets reachable.
- Pi image builds now pass `--ignore-scripts` when installing
  `@earendil-works/pi-coding-agent`.

## [0.39.0] - 2026-12-12

### Added

- Guild background delegation now works when you pin `pi.version` to `"1.10.0"`
  and rebuild your project image.

### Fixed

- The image build no longer fails when `.pithos` pins Pi 1.8.0 or later. The
  prompt-template display patch couldn't find the code it edits on those
  releases, so the build stopped before Pi was ready.

## [0.38.0] - 2026-12-12

### Changed

- **BREAKING:** Pi options must now come after `--pi`. Use
  `pithos --pi --continue` instead of `pithos --continue`, and the same for
  `--session`, `--model`, `-p` and every other Pi flag. Any flag Pithos doesn't
  own before `--pi` or `--` now fails with "unknown flag", so a typo such as
  `pithos --rebiuld` no longer launches Pi by mistake. Container commands
  (`pithos run -- bash`, `pithos run bash`) are unchanged.

### Removed

- **BREAKING:** The experimental managed broker mode is gone.
  `pithos --broker=status` and `--broker=workspace` now fail with "unknown
  flag", and the app tools and per-run Postgres it provided are gone with it.
  Run `pithos` without the flag.
- **BREAKING:** The `.pithos` `postgres:` and `env:` blocks only ever worked in
  broker mode. `pithos run` now refuses a `.pithos` with either block; delete
  the block.
- Pithos no longer writes home-use markers under `~/.pithos-home-leases/`.
  Older versions may have left that folder behind; it is safe to delete.

### Fixed

- The error for an old top-level `browser:` entry in `.pithos` no longer
  suggests `--browser=interactive`, which is refused. It now points to
  `--browser` (headless) or `--browser=host`.

## [0.37.1] - 2026-12-11

### Changed

- Pithos now mounts your personal rules from Pi's own global
  `~/.pi/agent/AGENTS.md` on the host instead of `~/.config/pithos/AGENTS.md`,
  so plain Pi and Pithos use the same file. Move the file if you created it
  for 0.37.0.

## [0.37.0] - 2026-12-11

### Added

- Pithos mounts `~/.config/pithos/AGENTS.md` from the host, if present, as Pi's
  global `AGENTS.md` in every project. Use it for your own tone and writing
  rules; edits apply on the next launch without a rebuild.

### Changed

- Pi's built-in instructions are now neutral working rules for any user.
  Personal tone and writing preferences moved out of the image; put yours in
  `~/.config/pithos/AGENTS.md`.
- Pi's built-in instructions now ask it to estimate a change's size first,
  stop and ask when the work grows past twice that, build the simplest
  version before hardening it, and state the cost of each decision it asks
  you to make. Rebuild the base image to use them.

## [0.36.0] - 2026-12-10

### Added

- `/commit` works in linked worktrees after a one-time `pithos worktree trust`
  in the primary checkout. Plain Pi launches from its registered worktrees then
  mount the primary's `.git` read-write. `pithos worktree untrust` revokes it.

### Changed

- Updated the base image's Bun runtime to 1.4.5. Rebuild the base image to use it locally.
- **BREAKING:** Pithos now includes `/commit`, `create_commit` and the
  Conventional Commit skill instead of Guild. Upgrade to Guild 0.17.0 or
  newer, or remove Guild. Upgrade or disable any older Atlas commit
  resources too. Update `.pithos` pins and restart with a rebuilt project
  image; do not mix the old and new workflow owners. Commits still require
  interactive approval.
- Conventional Commit subjects describe the problem for fixes and the value
  added for other changes, so generated changelog entries read naturally.

### Fixed

- `/resume` finds the same default project sessions in plain and broker launches.
  Older broker sessions stored directly in `.pi/sessions/` are kept in place;
  open them with `pithos --session-dir .pi/sessions --resume`.

## [0.35.2] - 2026-12-02

### Changed

- New projects use Pi's normal request timeout instead of Pithos's two-minute
  limit. Existing timeout settings remain unchanged. To return to Pi's default,
  remove `retry.provider.timeoutMs` from `~/.pi/agent/settings.json` inside the
  container once.

### Removed

- **BREAKING:** removed the Bun compatibility shim for stock Pi. The current
  base image already has native support. If your older local base lacks that
  support, refresh or rebuild it with Bun 1.4.2 or newer.

## [0.35.1] - 2026-12-02

### Fixed

- Pithos sets UI defaults only when it creates a project’s Pi settings file.
  Changes you make in `/settings`, such as switching to fullscreen or clearing
  a thinking override, now stick across runs. If an earlier run already reset
  a preference, select it once more after updating.

## [0.35.0] - 2026-12-02

### Added

- Guild background delegation now works when you pin `pi.version` to `"1.7.0"`
  and rebuild your project image.

## [0.34.0] - 2026-12-01

### Added

- `--browser=host`: Pi drives a dedicated Chrome window on your Mac that you
  can watch and use. It works in legacy and `--broker` runs. Pi sees only the
  tabs it opened. The profile lives in `~/.config/pithos/browser/profile`, so
  sign-ins persist across runs.
- `host_access.ports` in `.pithos`: the host ports that Pi, its headless browser
  and broker apps may reach. Pithos prints them at launch.

### Changed

- **BREAKING:** containers can no longer reach services on the host. Before,
  any container reached every service on the Mac through
  `host.docker.internal`, including ones bound only to `127.0.0.1`. Add the
  ports you need (for example a Postgres on the Mac) to `host_access.ports`.
- **BREAKING:** runs need a base image with `iptables`. An older base is
  refused with a message. Run `pithos` without `--no-build` to refresh the base
  and rebuild, or `pithos rebuild-base` for a local base.
- **BREAKING:** bare `--browser` now selects headless.
- **BREAKING:** `/browser` metadata is now version 2 (`browser.json`,
  `browser-command.mjs`).

### Removed

- **BREAKING:** interactive browser mode and its viewer (Xvfb, VNC).
  `--browser=interactive` is rejected with a pointer to `--browser=host`.

### Security

- Host guard: every container that runs Pi's code, or that Pi drives, gets
  firewall rules that block the host except allowed ports. Pi can't remove
  them. Each start checks that the host is unreachable and refuses to run if
  it isn't.
- The host-mode Chrome sends all traffic through a filter that refuses the
  Mac's own addresses, including names that resolve to them (`localtest.me`)
  and its LAN IP.
- Native Linux is not verified yet for the host guard; `--browser=host` is
  macOS only.

[Unreleased]: https://github.com/anton-kochev/pithos/compare/v0.43.0...HEAD
[0.43.0]: https://github.com/anton-kochev/pithos/compare/v0.42.0...v0.43.0
[0.42.0]: https://github.com/anton-kochev/pithos/compare/v0.41.1...v0.42.0
[0.41.1]: https://github.com/anton-kochev/pithos/compare/v0.41.0...v0.41.1
[0.41.0]: https://github.com/anton-kochev/pithos/compare/v0.40.0...v0.41.0
[0.40.0]: https://github.com/anton-kochev/pithos/compare/v0.39.0...v0.40.0
[0.39.0]: https://github.com/anton-kochev/pithos/compare/v0.38.0...v0.39.0
[0.38.0]: https://github.com/anton-kochev/pithos/compare/v0.37.1...v0.38.0
[0.37.1]: https://github.com/anton-kochev/pithos/compare/v0.37.0...v0.37.1
[0.37.0]: https://github.com/anton-kochev/pithos/compare/v0.36.0...v0.37.0
[0.36.0]: https://github.com/anton-kochev/pithos/compare/v0.35.2...v0.36.0
[0.35.2]: https://github.com/anton-kochev/pithos/compare/v0.35.1...v0.35.2
[0.35.1]: https://github.com/anton-kochev/pithos/compare/v0.35.0...v0.35.1
[0.35.0]: https://github.com/anton-kochev/pithos/compare/v0.34.0...v0.35.0
[0.34.0]: https://github.com/anton-kochev/pithos/compare/v0.33.0...v0.34.0
