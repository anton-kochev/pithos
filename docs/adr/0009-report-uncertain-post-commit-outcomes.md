# ADR 0009: Report an uncertain post-commit hook separately from a confirmed commit

- Date: 2026-12-06
- Status: Accepted (recovery rule for the enrolled primary only; host writes are not enabled)
- Extends: [ADR 0008](0008-keep-the-existing-primary-checkout.md)

## Context

A `post-commit` hook can notify another system. In the [disposable fixture](../linked-worktree-commit-feasibility.md#deferred-post-commit-what-survives-a-lost-reply), stopping the hook just before or just after it sent its notification left the same Git state and local record. On restart, Pithos could not tell whether the notification had been sent.

## Decision

For the enrolled primary (`/src/api`), once Pithos has independently confirmed the exact commit on the actual local branch and the expected host index, report the commit as confirmed. If Pithos cannot tell whether the hook finished, warn the operator and do **not** retry the hook automatically. For example:

> Commit `<sha>` confirmed on `main`. The `post-commit` hook outcome is unknown. Pithos did not retry it.

If the branch or index outcome is itself uncertain, do not report the commit as confirmed. This rule does not change ordinary-clone behavior or grant permission to publish a commit.

## Alternatives and trade-off

Retrying could deliver a missed notification, but could also send it twice. Reporting the whole commit as failed would hide a confirmed change to the branch. We accept that a notification may be missed rather than repeat a hook whose effects Pithos cannot verify.
