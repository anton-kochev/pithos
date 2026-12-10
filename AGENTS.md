# Pithos

## Scope

- Pithos is meant to stay a small launcher around Docker and Pi. Prefer the
  smallest change that works end to end, and delete before you add.
- Before starting a feature, estimate its size in lines and files. If the
  work grows past twice that, stop and ask before continuing.

## Product decisions

- Read the relevant Architecture Decision Records (ADRs) before proposing a
  change to product behavior.
- When we agree on a lasting choice, such as a CLI default, config contract,
  or permission boundary, record it in `docs/adr/NNNN-short-title.md`.
  Use the next number and keep one decision per file. Skip routine fixes.
- Record the date, status, context, what we chose and why, alternatives we
  considered, and the main trade-off. Mark it `Accepted` only after explicit
  agreement. Until then, keep it in the plan or mark it `Proposed`.
  Publishing a plan is not agreement to the ADRs in it, and an ADR records
  only what the user actually decided, not constraints the agent proposed.
- If one task needs more than three new ADRs, stop and ask whether the scope
  is still right.
- If we change our minds, write a new ADR, mark the old one `Superseded`,
  and link the two. Preserve the original reasoning.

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
6. `release.yml` builds the binary and creates the GitHub release with that
   version's changelog section as its notes. It fails if the section is
   missing or empty, so step 3 can't be skipped.
7. Check that the release workflow and the Homebrew formula workflow passed.
