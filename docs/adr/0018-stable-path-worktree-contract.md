# ADR 0018: Treat stable host paths as a condition of worktree support

- Date: 2026-12-09
- Status: Accepted (usage and permission boundary; implementation pending)
- Supersedes: [ADR 0014](0014-protect-trusted-primary-git-directory.md)
- Partially supersedes: the account-wide mount enforcement requirement in [ADR 0011](0011-trust-independent-host-docker-clients.md) for this supported workflow
- Follows: [ADR 0017](0017-rescope-linked-worktree-delivery.md)

## Context

Checking a host directory before launching Docker does not prevent another
process from replacing that pathname before Docker resolves it. Guaranteeing
its stability across Pithos sessions led to account-wide mount admission and
durable tracking of containers, helpers, and host control paths.

The operator explicitly accepted stable paths as a usage condition for the
simplified first version, rather than a guarantee against concurrent path
replacement that Pithos must enforce.

## Decision

While a participating session is starting or its container still exists, keep
the primary checkout, its `.git`, the selected linked checkout, and their
ancestor paths in place. Do not move, replace, or redirect those paths, or
expose them through additional overlapping writable mounts. The intended
primary workspace and linked workspace/shared-Git mounts are permitted;
broader or alternative writable views that can change their locations are not.
Ordinary edits and Git writes inside the approved repository remain supported.

Pithos checks the approved source identity, registered checkout relationship,
and the proposed mount layout before launching. It refuses observed invalid
or conflicting inputs. Those checks do not guarantee that another process
cannot change a path after inspection. Maintaining this condition is the
operator's responsibility across all sessions and Docker clients, including
containers left after a launcher exits.

For this workflow, Pithos need not establish an account-wide inventory or
durable admission ledger to prove the absence of competing mounts. The nested
primary `.git` bind and its global enforcement from ADR 0014 are no longer
required to establish the supported usage contract.

Keep the explicit repository-wide trust and revocation model from
[ADR 0012](0012-repository-wide-shared-git-approval.md) and
[ADR 0013](0013-opt-in-worktree-trust-commands.md). A checkout's `.git` pointer
does not authorize a new host mount. Preserve the existing Pi commit
confirmation and the one-writer-per-commit usage rule in
[ADR 0006](0006-one-git-writer-per-linked-worktree.md).

This changes the path-stability guarantee only. It does not grant Docker
access, expose host secrets, extend the shared-Git grant to raw commands or
app containers, or waive existing cleanup and uncertain-commit handling.
Existing preparation-only approvals do not automatically become usable.
Implementation and qualification must precede production availability.

## Alternatives and trade-off

Continuing account-wide admission would aim to enforce path stability across
concurrent sessions and crashes, at the implementation and maintenance cost
that prompted ADR 0017. Changing the primary checkout layout would conflict
with the retained workflow in ADR 0008. Independent clones would require a
separate step to put the commit on the intended host branch.

The chosen contract permits a smaller integration with ordinary Git and
Docker launches. Violating the stable-path condition can cause Docker to bind
a different source than the one Pithos checked. Pithos does not promise to
detect or contain that race, including when repository-controlled code causes
it. This limitation must be stated when granting trust and in user guidance.
