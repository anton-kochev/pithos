# ADR 0005: Allow brief target locks without a separate prompt

- Date: 2026-12-06
- Status: Accepted (permission boundary only)
- Extends: [ADR 0002](0002-pithos-owned-commit-workflow.md)
- Extended by: [ADR 0006](0006-one-git-writer-per-linked-worktree.md), which defines the one-writer rule for the whole commit attempt.
- Decision basis: the user agreed to “temporary blocking without separate approval” and asked what happens if a lock is left behind.

## Context

An IDE or another Git process can stage changes or move the target branch while Pithos captures it, or between approval and publication. Comparing the state twice is not a guarantee of coherent capture. Holding locks through the review would block normal work for as long as the user takes to decide.

## Decision

Allow Pithos to take short-lived Git-compatible locks for the verified target during capture, release them before Pi works or the dialog opens, and reacquire them to validate and apply the exact approved proposal. This does not require a separate prompt. A busy target must refuse promptly. Changed inputs need fresh approval. Unrelated worktrees must remain usable.

Before approval this permits only the temporary lock metadata, not changes to the host branch, index or working files. The [single host commit dialog](0004-host-dialog-for-linked-commit-approval.md) remains mandatory. This does not choose a locking protocol or enable production writes.

## Consequences and alternatives

An extra prompt for each lock would add interruptions without protecting against a crash; a Pithos-only lock would not exclude normal Git writers. Using locks Git respects means a hard kill or power loss can leave a file that blocks later Git writes. Short hold times reduce the exposure; they do not make a lock expire.

Before enablement, prove cleanup on normal completion, failure and cancellation, and safe handling of interrupted capture and publication. Do not remove a lock on age, path or PID alone. If recovery cannot safely establish that the specific lock still belongs to the interrupted operation, its writer is gone, and removal is safe for the current branch and index, stop and identify the target and lock for inspection. Safe recovery remains an open gate, not a feature delivered by this decision.
