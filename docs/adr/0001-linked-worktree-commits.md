# ADR 0001: Commit to the checked-out local Git branch

- Date: 2026-12-03
- Status: Superseded by [ADR 0002](0002-pithos-owned-commit-workflow.md)
  (workflow ownership) and [ADR 0004](0004-opt-in-shared-git-for-linked-worktrees.md)
  (permission boundary and mechanism). The local-branch outcome is retained.
- Decision basis: the user requested direct commits to linked worktree branches
  and endorsed the workflow and isolation direction in the discussion captured
  by published linked-worktree plan revision 12. The implementation contract
  has not been accepted.

## Context

A linked Git worktree keeps its working files in one directory but stores its
per-worktree metadata and shared repository data outside that directory.
Pithos mounts the checkout at its host path, so the linked Git metadata may be
missing inside Pi even when ordinary clones work.

The user wants to work in two linked worktrees and run Guild's `/commit` in
each. After approval, the exact commit must appear immediately on that
worktree's local branch on the host. An extra copy, push, cherry-pick or manual
host commit does not meet this need.

## Alternatives considered

- **Mount the shared Git directory read-write.** Native Git could work without
  mediation, but a container process would also be able to change unrelated
  refs, configuration and hooks. That is too much authority for a commit.
- **Use an independent clone.** This keeps the host Git directory isolated, but
  the commit lands in a different repository and needs another operation to
  reach the intended branch.
- **Private staging with a bounded host commit operation.** This preserves the
  host branch result without granting general access to shared Git metadata.
  It requires a trustworthy approval path and safe coordination of the branch
  and worktree index.

## Decision

Keep Guild's existing `/commit`, `create_commit` and single interactive commit
confirmation. Show the full message and staged file list. Approval must apply
to the verified worktree, actual branch, expected parent, exact staged tree
and message. A change to any of those inputs requires fresh approval. Preserve
partial staging and unrelated working changes. Ordinary clones must keep their
existing behavior.

Pursue private staging of both the Git index and objects. Only Pithos on the
host may publish the approved commit to the verified local worktree branch.
Do not mount the common Git directory read-write, expose a general host
Git or shell command service, or treat `--broker=workspace` as a Git grant.
The checkout's `.git` pointer and project configuration do not grant host
permissions.

## Consequences and open implementation choices

The direction avoids additional agent-facing commit tools and broad host
write access, but publishing a branch and settling its worktree index is not
one atomic operation. A lost reply may mean the commit already happened. The
implementation must account for concurrent changes and interruptions without
losing user staging, blindly retrying or rolling back other commits.

Before enabling host writes, prove that Pithos can verify consent for that
exact commit with the one existing interactive confirmation, that private
staging stays isolated, and that branch/index recovery is safe. If this cannot
be achieved, stop and bring the specific trade-off back to the user.
Transport, host consent mechanism, object storage, index recovery, version
negotiation and handling of hooks, filters and signing are still open. Do not
silently skip required repository policy or execute repository-supplied code
on the host.

The proposed initial scope is registered linked worktrees on existing named
branches with ordinary single-parent commits, subject to feasibility. Native
shell commits in linked worktrees are not promised. Qualify the compatible
Pithos/Guild pair with both plain Pi and `--broker=workspace` on Linux Docker
and macOS Docker Desktop before enabling the feature.

Checkout-specific Pi home volume names and a remembered broker default are
separate proposals, not decisions made by this record.
