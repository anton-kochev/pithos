# ADR 0014: Protect the Git directory's location in a trusted primary checkout

- Date: 2026-12-07
- Status: Superseded by [ADR 0018](0018-stable-path-worktree-contract.md)
- Extends: [ADR 0012](0012-repository-wide-shared-git-approval.md) and [ADR 0013](0013-opt-in-worktree-trust-commands.md)

ADR 0018 replaces the enforced path-stability guarantee with an explicit usage
condition. The original decision and reasoning below are retained as history.

## Context

The host must select the independently approved directory, and Docker resolves that directory's pathname when creating a bind. A normal writable primary checkout includes `.git` as an ordinary child directory. Verifying the name before starting another container does not ensure that it remains the same directory through creation.

## Decision

Before first trusting a primary repository, require existing Pithos Pi sessions with writable access that could change the approved Git directory's location to close. The operator accepted this one-time restart requirement. In subsequent trusted primary sessions, use a separate writable bind for the original `.git` at its existing path within the normal writable primary checkout. Preserve ordinary Git access to its contents. The linked checkout receives only its own working directory and that approved shared Git directory, at their original paths.

Coordinate host admission so overlapping Pithos mounts cannot invalidate this protection, and establish that the actual Docker mount behavior holds on supported hosts before enabling it. Refuse unknown or incompatible outstanding mounts rather than treating a successful path lookup as a mount lease. This is protection of the directory's location, not isolation of its contents or individual Git processes. Untrust can be performed without closing an existing admitted session and prevents future admission; it cannot remove existing binds.

## Alternatives and trade-off

Keep a single writable primary checkout bind and trust its naming state throughout later Docker creation, or return to a private filesystem view. Neither meets the agreed combination of explicit host source approval and simple shared Git access. Nesting a bind avoids changing the repository layout and needs no extra software, but requires a one-time session restart and mount admission checks. The nested mount is a technical candidate to qualify, not evidence of working production admission. Ordinary primary checkouts without trust retain their existing layout.
