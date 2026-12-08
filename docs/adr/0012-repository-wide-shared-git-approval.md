# ADR 0012: Approve shared Git access once per repository

- Date: 2026-12-07
- Status: Accepted (permission scope and workflow; not production enablement)

## Context

The Mac prototype committed directly to a disposable linked branch using Git's own worktree index and the existing Pi confirmation. The operator chose one permission for the entire repository, covering registered worktrees that exist now and ones created later.

## Decision

For this workflow, the operator explicitly approves a primary repository on the host. Normal plain and managed Pi sessions in any of its registered linked worktrees can then receive that repository's real `.git` as a writable mount. No per-worktree enrollment, launch flag or second commit prompt. `/commit` still asks in Pi before creating the commit. This permission does not apply to arbitrary raw commands or broker app containers.

The host remembers the repository outside project and container state. On each new launch it checks the approved primary identity and the selected checkout's registration in both directions. The checkout pointer is never authority to choose a new host mount source. Missing, stale, ambiguous or revoked approval grants nothing. Revocation prevents new admission; an already-created container retains its bind until removed. Private-preparation approvals cannot silently become writable permissions.

## Alternatives and trade-off

A per-checkout grant would let the operator select sessions individually but would add setup for every new worktree. A private staging view plus host publication could isolate writes but needs a separate publication mechanism. Instead we trust all registered worktrees equally: **any process in an admitted Pi session can change shared refs, registrations, hooks or config**, not just the current branch. The `/commit` confirmation governs the tool, not those other processes.

This supersedes the private-only publication rule in [ADR 0002](0002-pithos-owned-commit-workflow.md), the host dialog choice in [ADR 0004](0004-host-dialog-for-linked-commit-approval.md), and the blanket exclusion of `.git` from Pi binds in [ADR 0011](0011-trust-independent-host-docker-clients.md) for this expressly approved workflow. [ADR 0007](0007-remember-approved-primary-repositories.md) remains the contract for the older, narrower permission. No CLI spelling, storage format, real repository enrollment, or rollout is approved by this decision.
