# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Added the host-side `pithos worktree trust` and `pithos worktree untrust`
  commands for explicitly recording or revoking repository-wide linked-worktree
  Git permission. This prepares the opt-in workflow; the launchers do not consume
  the permission yet.

### Changed

- Updated the base image's Bun runtime to 1.4.5. Rebuild the base image to use it locally.
- **BREAKING:** On Linux and macOS, launching a container requires a readable
  login home owned by the effective OS account and not writable by group or
  others. If you use a custom `HOME`, ensure the account's actual login home
  also meets these requirements; the override no longer suffices on its own.
- **BREAKING:** Pithos now includes `/commit`, `create_commit` and the
  Conventional Commit skill instead of Guild. Upgrade to a Guild release
  that has removed those resources, or remove Guild. Upgrade or disable
  any older Atlas commit resources too. Update `.pithos` pins and restart
  with a rebuilt project image; do not mix the old and new workflow owners.
  Ordinary clone commits still require interactive approval. Linked-worktree
  commits are not enabled yet.
- Conventional Commit subjects describe the problem for fixes and the value
  added for other changes, so generated changelog entries read naturally.

### Fixed

- `/resume` finds the same default project sessions in plain and broker launches.
  Older broker sessions stored directly in `.pi/sessions/` are kept in place;
  open them with `pithos --session-dir .pi/sessions --resume`.

### Security

- Protect the host account's worktree admission state from Pi workspace and
  auxiliary bind sources, independently of `HOME` and web search settings.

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

[unreleased]: https://github.com/anton-kochev/pithos/compare/v0.35.2...HEAD
[0.35.2]: https://github.com/anton-kochev/pithos/compare/v0.35.1...v0.35.2
[0.35.1]: https://github.com/anton-kochev/pithos/compare/v0.35.0...v0.35.1
[0.35.0]: https://github.com/anton-kochev/pithos/compare/v0.34.0...v0.35.0
[0.34.0]: https://github.com/anton-kochev/pithos/compare/v0.33.0...v0.34.0
