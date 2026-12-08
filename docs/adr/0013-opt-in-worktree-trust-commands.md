# ADR 0013: Make linked-worktree Git access an explicit host command

- Date: 2026-12-07
- Status: Accepted (CLI contract; not yet enabled)
- Extends: [ADR 0012](0012-repository-wide-shared-git-approval.md)

## Context

A normal first launch should not require setup or grant access to Git metadata outside the workspace. Operators who want linked-worktree commits need a clear way to opt in and to revoke that permission later.

## Decision

The default is **untrusted for linked-worktree Git access**. Running `pithos` neither grants trust nor prompts for it. In the primary checkout, `.git` is already part of the workspace and `/commit` works as before. In an untrusted linked worktree, Pi starts and can edit files, but Pithos does not mount the external Git directory and `/commit` cannot create a commit there.

Run `pithos worktree trust` on the host from the primary checkout to opt in. Show which repository is being approved and explain that its current and future registered worktrees can receive writable access to its shared Git state. This is a one-time repository permission, not consent to an individual commit. Normal launch commands and the existing Pi commit confirmation stay unchanged.

Run `pithos worktree untrust` on the host from the primary checkout to revoke. Future launches receive no shared Git mount. An already-created container retains its mount until removed.

## Alternatives and trade-off

Trusting on first launch, or prompting during launch, would save a setup command but give an ordinary launch a new permission decision. Explicit opt-in keeps ordinary launches predictable and makes the broader Git access deliberate. This decision does not enroll any actual repository or select a storage format.
