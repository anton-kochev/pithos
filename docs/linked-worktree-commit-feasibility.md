# Linked-worktree commit feasibility

Initial evidence: 2026-12-03 (published plan revision 12, steps 2–3).
Follow-up: 2026-12-04 (revision 14, WT-02, WT-M source and image integration).
The original product outcome and permission boundary are recorded in
[ADR 0001](adr/0001-linked-worktree-commits.md). On 2026-12-04,
[ADR 0002](adr/0002-pithos-owned-commit-workflow.md) superseded its ownership
choice: Pithos owns the complete confirmed commit workflow.
[ADR 0003](adr/0003-coordinated-commit-workflow-cutover.md) accepts a one-time
cutover without backward compatibility for legacy workflow owners.

**No go for production host writes yet.** Basic Git staging isolation worked
in a disposable fixture. Independent host approval and safe branch/index
recovery have not been demonstrated.

**Local migration implementation is ready.** Pithos source now embeds and
loads the extension through normal Pi discovery, with Guild absent or migrated.
The companion removal is tested but remains a source handoff; the active
installation is unchanged. Actual companion integration and host launch
qualification are still required for WT-M completion and release.

## Environment and limits

- Git 2.39.5, Linux arm64 Pi container.
- The installed Pi and Guild versions are `1.6.0` and `0.16.0`, matching
  `.pithos`. The initial inspection used the shipped Guild package. The
  follow-up obtained and tested the matching companion source release.
  No installed package files were changed.
- Neither the `docker` nor the `pithos` executable is available inside Pi.
  The user confirmed the separate session-resume fix on a real macOS
  `--broker=workspace` launch; this same session resumed from its original
  transcript, and the broker app-status tool responded. No Docker socket is
  mounted. That confirms the managed launch and app grant for this ordinary
  checkout, not the disposable linked-worktree fixture or commit workflow.
  Linux Docker and macOS Docker Desktop commit qualification remain outstanding.

## Observed in a disposable Git fixture

Seeded a shallow local clone from an existing commit (`e217aedb7857`) of this
repository. The fixture had its own Git metadata, without hard links to the
source. No uncommitted user data was copied and no new commit was created.

For the ordinary clone and two linked worktrees named `api-a` and `api-b`,
created one partially staged tracked file, a separate unstaged edit, and an
untracked file. The two worktrees used different named branches at the same
parent. Recorded their refs, index bytes, diffs and working contents.

| Check | Observed result |
| --- | --- |
| Guild `/commit` dispatch and cancellation | Used an unchanged scratch copy of the exact shipped TypeScript with real Git and a test UI that could only decline. The command queued the commit workflow; `create_commit` captured HEAD and the staged tree and requested one confirmation with the full message and correct staged file list. Decline returned `cancelled` and left the clone's HEAD, index bytes, both diffs and working data unchanged. No-UI returned `interactive-approval-unavailable` without invoking Git. |
| Linked metadata missing | Verified each fixture `.git` pointer, its reverse worktree link and common directory. Temporarily moved only the disposable primary repository out of view. `git status --short` failed in both worktrees with exit 128 and `fatal: not a git repository: .../primary/.git/worktrees/api-a` (or `api-b`). Restoring the directory preserved both worktrees' state. This models a missing bind, not an actual container launch or volume-lock test. |
| Independent staging | Copied the fixture's objects (including staged-only blobs) and one worktree's index into private metadata, with the same branch and parent. Private `status`, `diff`, `diff --cached` and `write-tree` matched the original. Staging the remaining hunk created a different private tree. Both worktrees and the primary clone retained their original refs, exact index bytes, diffs and working files; the real `.git` pointers and all common object bytes were unchanged. Discarded the private state. |

All temporary repositories and the test adapter were removed. This only proves
core Git behavior for one stable fixture: it does not establish a safe source
snapshot across concurrent edits, validate arbitrary worktree registrations, or
exercise a real interactive approval, publication or recovery.

## Pinned Guild source baseline — WT-02 (2026-12-04)

Fetched the public [Guild 0.16.0 release source](https://github.com/anton-kochev/pithos-kit/tree/f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f/pithos.guild)
into a temporary checkout. Tag `pithos-kit.guild-v0.16.0` resolves to commit
`f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f`. Verified that `src/commit.ts`,
`src/guild.ts`, `src/safety.ts`, `skills/conventional-commit/SKILL.md` and
`package.json` are byte-for-byte identical to the installed Guild files.

Installed the release's locked test dependencies with `npm ci --ignore-scripts`
in the temporary checkout, using a separate home and temporary directory.
Ran the original Node test runner for the commit-specific files and cases,
without changing source, tests or package metadata:

| Test scope | Result |
| --- | --- |
| `pithos.guild/test/commit-tool.test.ts` and `test/commit-workflow.test.ts` | 28 passed. Covers approval, cancellation, missing UI, same-tip branch switches, staged-tree changes, reconciliation, the direct-commit guard, staging guidance and sole ownership. Two cases use real disposable Git repositories: active-merge refusal and successful commit with a verbatim message despite `commit.cleanup=scissors`. |
| Four commit cases in `pithos.guild/test/extension.test.ts` | 4 passed. Covers registration, both help entry points, `/commit` dispatch and the active/indeterminate Plan-mode gate. |
| Companion repository root `npm test` | 3 passed. Covers package identities, generated Atlas catalog consistency, lockfile roots and compatibility metadata. |

All 35 selected checks passed on Node 24.23.0 and Git 2.39.5. The package's
locked development test dependency is Pi 0.99.0, not the deployed Pi 1.6.0.
The successful commit uses a simulated confirmation callback; it is not a
human-approved interactive session. The explicit `noVerify` case is also
mocked, and the tests do not establish real hook behavior during a successful
interactive commit. Git commits created by the original tests were confined
to their disposable repositories, which the tests removed. The companion
source checkout remained clean. These results clear the source acquisition
and selected test portions of WT-02, not the remaining host checks.

### Migration inventory for WT-M

The source release confirms a focused workflow module and a few additional
ownership dependencies beyond the two standalone commit test files:

- `pithos.guild/src/commit.ts` owns the command, tool, help handlers and
  direct-commit guard. `src/guild.ts` registers it. The module uses
  `planModeState` from `src/safety.ts`, which Guild also needs for its own
  handover restrictions. Transfer the commit-specific behavior without
  removing Guild's remaining Plan protection or introducing a runtime Guild
  dependency in Pithos.
- The Conventional Commit skill, command/tool/skill metadata in
  `package.json`, and the two dedicated test files move or change owner.
  The four focused registration cases and exact tool-inventory assertions
  in `test/extension.test.ts` also need to follow the new ownership.
  Preserve Guild's unrelated tests and skill isolation.
- `pithos.guild/test/fixtures/navigation-runtime-probe-worker.mjs` expects
  `create_commit` in Guild's tool inventory. Atlas's `test/extension.test.ts`
  asserts the current Guild command/tool/skill catalog. Update those
  expectations where the ownership changes, regenerate the Atlas catalog,
  and rerun the companion root checks. Preserve historical migration records.

This inventory informed the local ownership migration and the companion
removal. The cutover and image integration are described below.

### Accepted sequencing adjustment — WT-02 and WT-02H

On 2026-12-04 the user agreed to separate the real host checks from the
local-only ownership migration, rather than give Pi raw Docker access.
WT-02 (`TSK-a3f52624`) is now the completed pinned source and automated
Git baseline. WT-02H (`TSK-d916a72a`) retains all unfinished real-host
checks below. WT-M can begin from WT-02; WT-03 and WT-04 require WT-02H.
WT-07 still requires completed WT-M and a recorded GO from WT-06.
Real baseline and migrated launch checks remain mandatory for completion
and release of the migration, even if its local implementation is ready.
This is a sequencing change, not an approval to enable host writes.
The published plan revision 14 records the original ordering; incorporate
this adjustment at its next controlled Plan-mode publication.

## Local ownership transfer — WT-M (2026-12-04)

The new [commit extension](../commit/README.md) is transferred from the
verified Guild 0.16.0 source, with MIT license and notice attribution. It
contains `/commit`, `create_commit`, the Conventional Commit skill, the
commit-specific Plan-state reader and direct-commit guard. It has no runtime
Guild dependency. Its private package manifest runs tests only; no separately
published package is needed.

The transferred workflow retains the existing staged-tree and HEAD checks,
full-message approval, ordinary Git hooks, cancellation and outcome
verification. It adds conservative local-only gates: refuse linked or missing
Git metadata before sending staging instructions and before approval, recheck
repository support after approval, and refuse `create_commit` in active or
indeterminate Plan mode. `/commit` does not start a staging turn if the tool
is disabled or approval UI is unavailable. The skill tells the model to stop
before staging under the same conditions. Skill help is handled only when
Pi has selected this extension's own skill, not an omitted or differently
owned skill. These are local workflow safeguards, not a filesystem sandbox or
a host Git authorization mechanism.

| Test scope | Observed result |
| --- | --- |
| `npm --prefix commit/extension test` | 51 passed: 46 workflow cases and 5 launcher cases. Real disposable repositories verify partial staging, preserved unrelated edits and untracked files, exact parent/tree/message, normal hooks, hook rejection and unchanged staging on decline. Launcher fixtures verify both runtime routes, unchanged settings and arguments, image updates, collision refusal, redirected directories, incomplete bundles and bare-base startup. |
| Isolated Pi CLI probes | 102 cases passed across Pi 1.2.0, 1.6.0 and 1.7.0 on Node 24.23.0 and stock Bun 1.4.2. The 34 cases per version cover explicit and default resource discovery, one command/tool/skill owner, both help paths, independent resource selection, settings exclusions, tool allow/exclude lists, resumed Plan state, no-UI refusal, reload, migrated Guild and actual Plan 0.7.0 entry/reload/exit with tool restoration. |
| TypeScript | Strict no-emit checks of extension sources and TypeScript tests passed against the three Pi versions' declarations (TypeScript 5.9.3, isolated companion test dependencies). |
| Rust packaging and launcher regressions | 1,114 unit/integration tests and 5 doctests passed, 6 ignored, zero failures. The timed-out full-suite invocation was completed in smaller groups, including all 35 `managed_pi` cases. Formatting and Clippy passed. New tests verify exact runtime-only extraction for both build contexts and fingerprinted bundle inclusion in generated images. |
| Container startup and instructions fixtures | 12 entrypoint, 3 skill-mount and 1 Pithos-instructions check passed. These are local fixtures, not Docker daemon qualification. |
| Migrated Guild source | Full package suite independently rerun: 954 passed, 2 existing opt-in skips, zero failures. The unmodified source baseline had 981 passed and the same 2 skips; the difference is the transferred commit cases and replacement ownership assertions. Typecheck and `npm pack --dry-run` passed. |
| Atlas and companion root | 129 Atlas checks and 3 root checks passed. Atlas typecheck and dry-run pack passed; regenerating the catalog from all 13 manifests produced the same reviewed diff. |
| Affected Guild evaluation setup | All 6 fixture tests and evaluation typecheck passed. The fixtures use an inert Docker CLI, not a real daemon; the broader evaluation and opt-in deployed-runtime suites were not run. |

New local refusal, help and staging-guidance tests failed for their
intended reasons before the corresponding fixes. The companion's ownership,
registration, catalog and asset assertions also failed before removal,
then passed. The local tests
use simulated approval responses and deliberately isolated Git repositories.
They do not establish a human-approved commit in an actual Pithos launch,
atomic publication against concurrent changes, or independently trusted host
approval.

The runtime probes use fresh offline Pi homes and disposable sessions, both
with explicit resources and via the shared launcher pointed at an image-style
bundle. Pi 1.2.0 uses an isolated stock installation. Pi 1.6.0 uses the
installed package with the existing Guild runtime on the Node route; Pi
1.7.0 uses a scratch installation with the same existing overlay applied.
Both also run on stock Bun. Actual migrated Guild source is selected for
coexistence tests; the actual Plan 0.7.0 package is used for the lifecycle
checks, in print mode without model calls. The earlier synthetic session
entries also test the commit tool's independent Plan-state gate.

CI runs the local tests, stock base-version Node probes, and Node probes in
the existing pinned Pi 1.6.0/1.7.0 overlay loop. The Bun and companion-source
probes were run locally. This establishes native resource loading and Plan
behavior for those configurations, not full interactive Pithos launches or
human approval. No loader API or overlay change was needed for the cutover.

### Durable companion handoff

The reviewed removal was prepared as a local, untracked handoff patch,
`commit/migration/pithos-kit-guild-0.16.0.patch`,
against `pithos-kit` commit `f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f`.
The patch removes Guild's commit implementation, registration, skill and
metadata, moves behavior coverage to Pithos, and updates the Atlas catalog
and migration guidance. Guild's own Plan/delegation safety, TDD, unrelated
Clio commits, existing release pins and historical migration records remain
unchanged. A clean archive of the pinned revision accepted the patch and
reproduced all 18 changed paths byte-for-byte (or deleted them as intended).

The companion patch is unreleased. No installed package, live repository
ref, staging set, package setting or grant has been changed. The source
handoff is still needed because the normal companion checkout is not available
here. Apply the changes in `pithos-kit`, verify them against its source and
delete the local patch once they are retained there. Stop old sessions
and coordinate the Pithos and Guild upgrade before starting the new workflow.
Old Pithos with migrated Guild has no workflow; new Pithos with an old active
owner is unsupported. The breaking upgrade instructions are now documented
in the Pithos README and Unreleased changelog.

### Accepted coordinated cutover and image integration

An earlier design tried to automatically choose between legacy and new
workflow owners. Inspection of Pi 1.6.0/1.7.0 found no qualified public API
for selecting the command, tool, skill and guard as a unit across startup
and reload. The CLI's inline extension options cover only part of that
selection, public tool inventories are filtered, and skills can be added
later in resource discovery. Initial duplicate-tool refusal does not by
itself guarantee whole-workflow ownership on reload.

On 2026-12-04 the user explicitly dropped backward compatibility for this
migration. ADR 0003 accepts the coordinated cutover with Guild absent or
migrated. Automatic selection of legacy owners is no longer a requirement,
and its missing API is no longer an implementation blocker. Do not support
mixed old/new owners or silently repair settings.

Pithos now embeds the six runtime bundle files (including the license and
notice) from `commit/extension/` into the build context (`src/embed.rs`). All generated project Dockerfiles
install the bundle at `/opt/pithos-commit`, readable by Pi but owned by the
image, with an asset fingerprint in the Dockerfile text. Both the ordinary
and managed image cache keys therefore change when the bundle changes. Tests,
the test manifest and the companion patch are excluded from the bundle.

Both launch paths already use `scripts/pi-launch`. It now exposes the bundle
using the normal Pi extension and skill locations in the persistent home:
`~/.pi/agent/extensions/pithos-commit` and
`~/.agents/skills/conventional-commit`. Only the resource links persist, not
implementation copies. The skill location avoids the existing `PITHOS_REPO`
skills bind mount. Existing conflicting entries and redirected parent
directories are refused rather than overwritten. Native Pi settings, CLI
arguments, resource filters and runtime selection remain in charge; there
is no additional loader patch, ownership shim or separate published package.

The new runtime tests qualify the base image's Pi 1.2.0 as well as the pinned
1.6.0/1.7.0 versions, including migrated Guild, absent Guild and Plan. No new
Pi version floor was imposed. The remaining WT-M gates concern the real
companion checkout, coordinated package pins and actual host qualification,
not automatic legacy compatibility.

## Remaining WT-02H host checks

Use a host with Docker and the actual Pithos launcher, not the current Pi
container. Use a disposable ordinary clone and two worktrees on distinct named
branches, with fresh, distinct checkout basenames so existing Pi home volumes
are not reused. Match the Pi 1.6.0 and Guild 0.16.0 pins and record the actual
versions loaded; exclude unrelated automated commit features in the fixture.

1. In the ordinary clone, stage part of a tracked file, keep its other hunk
   unstaged and leave independent unstaged/untracked changes. Record the
   branch, parent, staged tree, file list and both diffs. In an interactive Pi
   launch, run `/commit` and approve one exact fixture commit. Verify the
   actual branch's new parent, tree, full message, surviving changes and
   normal hook behavior. Check decline leaves the staging intact.
2. In each linked fixture, capture the same baseline state and run
   `git status --short` inside both plain `pithos` and
   `pithos --broker=workspace`. Record the exit status, diagnostic and actual
   workspace/metadata mount behavior. Do not confuse startup or home-lock
   failure with the missing Git metadata. Do not attempt production linked
   host commits.
3. Exit the fixture sessions and compare the real worktree refs, indexes,
   staged/unstaged diffs and working files with their captured state. Record
   any difference. Do not remove or reuse existing user volumes.

Until the human-approved ordinary-clone baseline and both actual launch paths
are verified, WT-02H remains blocked. After the companion cutover, repeat the
interactive ordinary-clone checks with the new Pithos workflow and Guild
absent or migrated, in plain and managed sessions. Check sole command/tool/
skill ownership, native resource selection, Plan, reload and cancellation.
Repeat the linked-worktree refusal checks without mounting shared metadata.
These real launcher checks remain mandatory for WT-M completion and release.
Later Linux/macOS linked-commit qualification and the separate host-write GO
remain outstanding regardless of these results.

## What the pinned client and launchers do today

Guild's `create_commit` captures the symbolic HEAD and its resolved hash, then
calls `git write-tree` and derives the staged file list from immutable trees.
After `ctx.ui.confirm`, it rechecks HEAD and the staged tree. It runs the
local Git commit in Pi's working directory and verifies the captured target's
parent, tree and complete message. An ambiguous result needs reconciliation;
the tool does not attempt ref rollback. The staging skill uses Git before
calling the tool, so replacing only its final commit command would not solve
linked metadata visibility or preserve private staging by itself.

The ordinary launcher in `src/docker/run.rs` (`render_run_args`, `run_inner`)
binds the checkout at its host path and inherits the user's terminal for the
Docker CLI. `src/docker/managed/probes.rs` (`start_pi_with_search_socket`)
uses a fixed mount set, launches through `InteractiveChild::start` in
`src/lifecycle/interactive.rs`, and also inherits the terminal. Neither path
adds the linked worktree's external Git metadata to that mount set. Setting
`safe.directory` does not supply it.

In both launch paths the existing Guild confirmation happens inside Pi. The
successful local callback is not evidence that a host-owned operation was
approved for a particular tree, message and branch. Passing that callback's
result to a host endpoint would not establish the required permission
boundary. The Docker broker grant is not a substitute for this proof.

## Next proof and stop condition

Under ADR 0002, Pithos now bundles the `/commit` command, `create_commit`
tool and their existing local workflow in source. The candidate to evaluate is one
host-owned interactive confirmation for linked worktrees, instead of asking
first inside the container. Ordinary clones retain their current local
confirmation. The host interaction must be independent of untrusted
container output and input. The ownership decision is accepted; no transport
or UI design has been accepted or proved. The one-time migration from Guild
can preserve local clone behavior without enabling host writes.

Before clearing the implementation gate:

- Prove the confirmation in both actual launch paths, including fresh approval
  when the branch, parent, staged snapshot or message changes. Establish how
  the host can trust the displayed commit and the user's choice. If this needs
  an additional prompt or broader authority, take the trade-off to the user.
- Verify stable, approved worktree identity and private staging while other
  worktrees are writable. Refuse unsafe or changed sources.
- Demonstrate exact publication and safe recovery in the disposable fixture,
  including interference with the host index, interruption between branch and
  index updates, and a lost reply after mutation. Neither this experiment nor
  a conditional ref update alone proves that recovery.
- Resolve supported Git, Pi and bundled extension versions, author identity
  and repository policy before choosing a production contract. Verify the
  one-time migration from Guild separately, with exactly one owner of the
  command, tool and skill.

Host writes must remain disabled while any of these are unresolved. The
feasibility experiments did not change runtime permissions, home naming or
broker defaults. The local-only ownership migration is tracked separately.
