# Pithos

## Changelog

`CHANGELOG.md` follows [Keep a Changelog 1.0.0](https://keepachangelog.com/en/1.0.0/).

- Any user-visible change (feature, behavior change, fix, removal, security)
  adds an entry under `## [Unreleased]` in the same commit or PR. Skip
  internal-only changes (refactors, tests, CI) unless users notice them.
- Use only these sections, in this order: Added, Changed, Deprecated, Removed,
  Fixed, Security.
- Write for users, not for code reviewers: say what changed for them and what
  they must do. No file paths or internals unless the user touches them.
- Prefix breaking entries with `**BREAKING:**` and say how to migrate.

## Releasing

1. Wait until CI on `main` is green.
2. Pick the version with SemVer. While on 0.x, breaking changes bump the minor
   version.
3. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`,
   add a new empty `## [Unreleased]` above it, and update the compare links at
   the bottom.
4. Bump `version` in `Cargo.toml` and the `pithos` entry in `Cargo.lock`.
5. Commit `chore: release vX.Y.Z` on `main`, tag `vX.Y.Z`, and push both.
6. After `release.yml` creates the GitHub release, set its notes to that
   version's changelog section:
   `gh release edit vX.Y.Z --notes-file <section>`.
7. Check that the Homebrew formula workflow passed.
