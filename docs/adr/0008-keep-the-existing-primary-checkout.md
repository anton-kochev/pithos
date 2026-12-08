# ADR 0008: Keep the original primary checkout for concurrent Pithos sessions

- Date: 2026-12-06
- Status: Accepted (layout requirement; isolation and commit handling are not qualified)
- Extends: [ADR 0007](0007-remember-approved-primary-repositories.md)

## Context

The operator wants to work in `/src/api` and `/src/api-a` with Pithos at the same time. Today a writable bind of the entire primary checkout includes `/src/api/.git`, which also holds the registration Pithos needs to verify `api-a`. Remembering the primary's identity does not protect the contents of that directory.

## Decision

Keep `/src/api` as the original primary working copy, with its real `.git` in place. Investigate concurrent primary and linked sessions under that constraint. Do not require a repository migration, a replacement clone, or converting `/src/api` into a linked worktree. The user explicitly prioritized keeping the existing checkout over a layout with a separate host-only primary. The remembered approval and unchanged launch commands from ADR 0007 still apply.

## Alternatives and trade-off

A separate host-only primary with two linked working directories would isolate the shared metadata more simply, but it changes the layout the user wants to keep. Refusing every primary session for the duration of enrollment would preserve the layout but defeat concurrent work. Neither is the intended workflow.

Keeping the layout puts the isolation work in Pithos. One candidate is to expose the live working files while providing private Git metadata inside the enrolled primary's container. This is not a decision to change the primary's confirmation, bypass hooks, or enable host writes. The ordinary-clone contract in [ADR 0002](0002-pithos-owned-commit-workflow.md) still stands. If no design can preserve the required behavior while protecting the shared metadata, bring that specific trade-off back to the operator.
