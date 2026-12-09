# ADR 0011: Trust independent host Docker clients not to bypass worktree admission

- Date: 2026-12-07
- Status: Accepted for independent Docker clients; the blanket Git mount exclusion is superseded for explicitly approved repositories by [ADR 0012](0012-repository-wide-shared-git-approval.md), and account-wide mount enforcement for the stable-path worktree workflow is superseded by [ADR 0018](0018-stable-path-worktree-contract.md).
- Extends: [ADR 0008](0008-keep-the-existing-primary-checkout.md)

The original decision below is preserved. ADR 0018 makes stable paths and the
absence of additional overlapping writable mounts an operator-maintained
condition for the simplified worktree workflow.

## Context

If Docker attaches one mounted view to two containers, the file server can see a single authenticated client. Confirming removal of the first container does not establish that the second never received the view. Pithos controls its own launch paths, not every request a separately authorized host Docker client sends to the daemon.

## Decision

The operator explicitly agreed to trust people and tools with independent host Docker access **not to bypass Pithos admission**. Pithos must still isolate its plain and managed sessions, account for outstanding and proposed mounts (including auxiliary binds), and refuse known conflicts or incomplete inventory. A trusted host client is not evidence that a specific launch, mount or removal succeeded. Pi and repository-controlled code gain no Docker or Git authority. The real primary `.git` must stay out of every Pi bind.

## Alternatives and trade-off

A stronger promise would require mediating independent daemon clients or controlling the daemon itself. The chosen design avoids daemon-wide changes but cannot protect a view against a Docker administrator deliberately attaching it elsewhere. This is not consent to mount a checkout, install software, select a filesystem backend, or enable host commits. [ADR 0010](0010-no-separate-install-for-worktree-support.md) still applies.
