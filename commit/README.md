# Confirmed commit workflow migration (unreleased)

[ADR 0002](../docs/adr/0002-pithos-owned-commit-workflow.md) moves the confirmed commit workflow into Pithos. [ADR 0003](../docs/adr/0003-coordinated-commit-workflow-cutover.md) accepts a one-time breaking cutover instead of supporting legacy owners.

The Pithos source and image integration are implemented. The development checkout now uses Guild 0.17.0 and Atlas 0.11.2 with the rebuilt Pithos bundle. Companion integration, local runtime compatibility and the core current-cohort macOS host baseline are verified. See the feasibility evidence for the incomplete supplemental UI checks and remaining linked-worktree qualification. Linked-worktree commits are not enabled.

The [initial linked-worktree usage rule](../docs/adr/0006-one-git-writer-per-linked-worktree.md) is one Git writer per target during `/commit`, not one tool per worktree for an entire session. IDE review, running the project, and work on other branches in other worktrees are fine. This is a rule for the proposed feature, not a way to enable it today.

## Local workflow

`extension/` contains the command, tool, skill, license and tests transferred from Guild. It is not a separate npm package. Generated project images contain only the runtime files and notices under `/opt/pithos-commit`. Their fingerprint participates in the ordinary and managed image cache keys.

Both launch paths use `scripts/pi-launch`, which exposes the bundle through `~/.pi/agent/extensions/pithos-commit` and `~/.agents/skills/conventional-commit`. These are image-owned resource links, not copies of the implementation in the persistent home. The launcher does not rewrite settings, inject resource arguments or overwrite conflicting user entries. Pi selects the resources using its normal discovery and tool filters on startup and reload.

Run the local tests with Node 24:

```sh
npm --prefix commit/extension test
```

To test an actual Pi installation without using the active agent's home, packages or models:

```sh
PITHOS_TEST_PI_PACKAGE=/path/to/pi-coding-agent \
  PITHOS_TEST_BUN=/path/to/bun \
  npm --prefix commit/extension run test:runtime
```

Omit `PITHOS_TEST_BUN` to run only the Node route. Set `PITHOS_TEST_MIGRATED_GUILD` to the migrated companion's `pithos.guild` directory to include tests with its actual resources. Set `PITHOS_TEST_PLAN_PACKAGE` to a Plan package directory to exercise Plan entry, reload and exit with the bundled workflow. The tests use temporary homes, sessions and image-style bundles, without a model request. They cover both explicit resources and discovery through the shared launcher; they do not replace real Docker launches or a human-approved commit.

## Simpler linked-worktree prototype (historical qualification)

The [disposable Mac runbook](qualification/shared-git-mac.md) records the prototype that opened a primary and linked Pi together. The linked session got write access to the generated repository's real `.git` and used the existing Pi confirmation. Its source digest belongs to the original reviewed fixture; do not rerun the historical command with current sources or use a real checkout. Normal launch commands and the production refusal have not changed.

## Remembered repository approval (qualification only)

[ADR 0007](../docs/adr/0007-remember-approved-primary-repositories.md) keeps both launch commands unchanged. The host remembers the primary repository; it still has to verify each linked worktree. This is separate from permission to commit.

`python3 -B commit/qualification/test_repository_approval.py` exercises enrollment, automatic lookup in fresh processes and revocation using disposable directories. It does not enroll your checkout or write to your home. The host CLI now provides preparation-only `pithos worktree trust` and `pithos worktree untrust`; these record or revoke permission without activating a shared Git mount. See the [current admission requirements and qualification evidence](../docs/linked-worktree-commit-feasibility.md).

`python3 -B commit/qualification/test_primary_view.py` tests the original primary and a linked checkout together in disposable directories. It checks private staging, including partial changes, and shows why a directory of hard links cannot keep top-level edits live. It does **not** isolate the filesystem or run Pi. See [the results and the primary commit constraint](../docs/linked-worktree-commit-feasibility.md#keeping-the-original-primary-what-private-staging-solves). The [Mac FSKit runbook](qualification/fskit-mac.md) uses plain scratch files, **not** a checkout, to check whether Docker Desktop sees edits through a host filesystem extension. The [real-host result](../docs/linked-worktree-commit-feasibility.md#mac-primary-test-the-file-transport-before-building-a-git-filter) is pending; neither launcher is involved.

`python3 -B commit/qualification/test_primary_hook_review.py` exercises one **simulated** review of an enrolled disposable primary, then real Git hooks on a separate private copy. It checks vetoes, changes to the reviewed message or tree, and why a private `post-commit` notification is not proof of a host commit. No host branch is published. See [the results and remaining hook limitation](../docs/linked-worktree-commit-feasibility.md#one-review-and-normal-hooks-in-the-enrolled-primary-private-candidate-only).

`python3 -B commit/qualification/test_post_commit_delivery.py` interrupts a fixed private `post-commit` hook just before and after its effect. It uses a pre-seeded disposable Git checkout, not a host publisher. See [which lost replies can be recovered without running the hook twice](../docs/linked-worktree-commit-feasibility.md#deferred-post-commit-what-survives-a-lost-reply).

`python3 -B commit/qualification/test_deferred_primary_hooks.py` connects private commit preparation to that delivery check. Three fixed policy hooks run during preparation; the optional `post-commit` hook waits for the fixture's settlement confirmation. See [the verified cases and limits](../docs/linked-worktree-commit-feasibility.md#private-preparation-with-a-deferred-post-commit-hook). Nothing is installed in your checkout.

## Private staging in Docker (qualification only)

`qualification/private_docker.py` tests the private Git view with a local Linux-container Docker daemon. It does not launch Pi or create a linked commit. No Pithos build or provider login is needed. Use a non-root account and an **already cached, trusted** `ghcr.io/anton-kochev/pithos:base` image; the probe will not pull it. Use a local Docker socket and leave `DOCKER_CONTEXT` unset.

From the Pithos checkout in a trusted **host** shell (bash or zsh), copy the probe outside all active Pi mounts. Review or verify that private copy before executing any of it on the host. A Python check inside the runner cannot establish trust in code that has already started.

```sh
probe=$(mktemp -d "$HOME/pithos-private-probe.XXXXXX")
cp commit/qualification/{capture_window.py,host_baseline.py,observer.ts,private_docker.py,private_docker_guest.py,private_staging.py,selected_staging.py} "$probe/"
(cd "$probe" && LC_ALL=C shasum -a 256 *.py observer.ts | shasum -a 256)
# After verifying the digest against the reviewed copy:
(cd "$probe" && python3 -EsB private_docker.py)
```

The probe creates a fresh `~/pithos-private-view-*` fixture. Both the synthetic worktree and its private Git seed are mounted **read-only**. Only a temporary filesystem inside the container holds writable Git metadata. There is no common Git directory, sibling mount, home, credential or socket bind. Before starting, the host checks Docker's configured and resolved mounts. On macOS only it accepts Docker Desktop's `/host_mnt` prefix for the same source. The host compares actual Git output before and after private staging against a separate private control. After removing the container by its exact ID, it checks that the original checkouts and seed still match their snapshots. Once fixture setup completes, the fixture and `evidence/private-docker.json` are retained even on failure. If cleanup is uncertain, preservation is unverified; inspect the reported fixture container rather than pruning Docker. A pass establishes standalone Docker mount viability on that host, not plain or managed Pithos launcher support.

## Companion release

Guild 0.17.0 removes the transferred commit resources, and Atlas 0.11.2 updates its bundled companion catalog. Both release tags resolve to [`e9c29f6`](https://github.com/anton-kochev/pithos-kit/tree/e9c29f6b5ed49c72c30374a46f3bd5591e934197) in `pithos-kit`. The released implementation and tests match the reviewed source handoff, and the installed packages match their tagged source.

The temporary migration patch has been retired. No patch application or modification of installed npm packages is needed. Guild's delegation, TDD and Plan restrictions remain with Guild.

## Coordinated cutover

1. Qualify a Pithos build with migrated Guild or with Guild absent, in both plain and managed sessions.
2. Stop old sessions. Upgrade together and change affected `.pithos` package pins explicitly. Remove or disable any older Guild or Atlas resources that still own `/commit`, `create_commit` or the Conventional Commit skill. Restart with a rebuilt project image.
3. Check that there is one confirmed commit workflow. Older Pithos with migrated Guild lacks the workflow; newer Pithos with legacy owners is unsupported. Do not launch a mixed pair during the update.

No automatic legacy-owner selection, extra loader patch or compatibility shim is needed. Coordinate the package update with a compatible Pithos build. The development checkout already uses the migrated companion releases. Both ordinary commit launch paths have been verified on macOS Docker Desktop; linked-worktree host writes remain gated.

See the [feasibility evidence](../docs/linked-worktree-commit-feasibility.md) for verification results and outstanding real-host checks. The [host acceptance runner](qualification/host_baseline.py) creates disposable ordinary and linked fixtures, guides the interactive checks and compares the host Git state afterwards. Run it on a real Docker host, not inside Pi; its offline tests do not clear the host-write gate.
