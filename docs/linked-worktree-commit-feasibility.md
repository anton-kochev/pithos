# Linked-worktree commit feasibility

**Current direction (2026-12-09):** [ADR 0017](adr/0017-rescope-linked-worktree-delivery.md)
pauses expansion of general admission. [ADR 0018](adr/0018-stable-path-worktree-contract.md)
accepts stable host paths as a usage condition for the simpler workflow. The
experiments and next-step descriptions below preserve the earlier investigation;
they do not require continuing the superseded global path-stability design.
Shared-Git production launch support remains disabled pending implementation
and qualification of the revised contract.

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

**Local migration and companion integration are verified.** Pithos embeds
and loads the extension through normal Pi discovery, with Guild absent or
migrated. Guild 0.17.0 and Atlas 0.11.2 contain the companion removal, and the
rebuilt development checkout uses the matching Pithos bundle. Real macOS
ordinary and managed baseline evidence now supports the current-cohort
migration. The additional plain-session UI observations remain incomplete;
Linux/macOS linked-commit qualification and the separate host-write gate
are still outstanding.

## Simpler trust model: disposable prototype only

The operator approved a separate experiment: let Pi write a **generated repository's** real `.git`, and keep the existing Pi confirmation. Other processes in that session could also change shared refs, objects, configuration or hooks; the prompt governs the commit tool, not the mount. This is not a change to the production permission boundary or to ordinary clones. Private filesystem transports and their licenses are not needed for this experiment. No license selected.

`shared_git_fixture.py` creates `api` and `api-a` from scratch with distinct partially staged changes. It chooses the common path as `api/.git` and checks host registration in both directions. Only the generated extension copy recognizes the exact linked cwd/admin/common tuple. The shipped command, staged-tree checks, confirmation, Git commit and reconciliation code are used in that copy. The offline fixture substitutes a fixed proposal for the model turn; it does not decide the confirmation answer or test model-driven staging.

Two real Pi 1.6.0 processes were open concurrently on Linux using direct paths, **not Docker**. In the linked TUI, scripted terminal input invoked `/commit`, dismissed its existing dialog, then in a fresh linked session invoked `/commit` and accepted. The primary Pi stayed open. Independent Git checks found no branch/index/working changes on decline. On approval only `feature-a` advanced (`4045e5d27e1646e30f9d77cd51150e2a2a99050a` → `b761749f987c1a915905cb02772b2960c482f23a`), to exactly the expected tree and message. The primary's staged contents and both remaining working edits survived. This proves the workflow path with scripted input, not a human Mac approval or actual mount inventory. Normal Pithos launchers remain unchanged.

**Mac Docker Desktop, disposable shared repository:** checked the operator's `_vd3_v35` report against all ten reviewed source digests, the configured and resolved bind lists in all 15 inspections, and the reported Git objects. The ready primary stayed up across both linked starts. Decline left both branches and indexes unchanged. Approval moved only `feature-a` from `f617500ab81c855e6b1118e6dfba2fee867428ed` to `79630c73e3b3533948a53fc6f8504b41b0adf74e`, tree `7fde27e3f63b8b20b69f86fc2b9dd79dc620dcbd`; both unstaged edits and the primary's staged edit survived. This closes the Mac prototype check, not production admission. No repeat requested.

**Normal launch integration:** `run_inner` in `src/docker/run.rs` serves both plain Pi and raw commands. A grant for Pi must not be added unconditionally to their shared mount list. `registered_linked_checkout_alone_never_adds_a_git_mount` drives the real CLI with a generated registered worktree and a recording Docker double, checking both a normal Pi launch and the raw command `-- pi`. Without a grant neither passes the primary path to Docker. The managed launcher separately records expected mounts and checks both Docker inventories in `src/docker/managed/probes.rs`; adding only a Docker argument there is insufficient.

[ADR 0007](adr/0007-remember-approved-primary-repositories.md) permits private preparation only. A shared writable mount needs a **different, explicit host grant**; do not promote an existing approval. [ADR 0012](adr/0012-repository-wide-shared-git-approval.md) chooses one grant for every present and future registered checkout of the primary. With a writable `.git`, registration records themselves are mutable from Pi; they are consistency checks, not independent per-checkout consent. In the disposable registry probe, a fresh lookup refused the private-only grant, accepted both existing worktrees and one created after explicit writable approval, refused another repository's worktree, and refused after revocation. No normal launcher consults this probe. [ADR 0013](adr/0013-opt-in-worktree-trust-commands.md) accepts explicit `worktree trust` / `worktree untrust`, off by default. The Rust CLI now prepares an identity-bound permission, displays the primary and `.git` paths with a default-no terminal prompt, and records/revokes permission without a Docker request or changing `.pithos`. A disposable PTY test declined, approved and revoked; piped input was refused. Host-control mount checks also refuse the permission store. Managed durable intent can record the exact optional common mount and its configured/effective inventories. Neither normal launcher consumes that permission yet. The host registry tests now cover saved identity after relocation, abandoned publication recovery, and a failed directory sync followed by a retry. The worktree commit extension can accept a matching container-local layout hint (not a permission), requires a named local branch and shows it in the existing confirmation. Disposable real-Git tests cover approval, decline, independent primary index/refs, mismatched hints and detached HEAD. Both argument renderers can attach that hint to a host-selected layout; actual launch inputs still omit shared Git.

**Outstanding admission boundary:** a successful registry lookup identifies the approved source at inspection time. Docker still resolves a host pathname when creating a bind. We must ensure that the source and its naming ancestors remain stable through creation, including when a primary Pi session has a writable workspace, and keep revocation coordinated with admission. A nested `.git` mount in a trusted primary session is a candidate to protect the directory's name while allowing normal Git writes. In [ADR 0014](adr/0014-protect-trusted-primary-git-directory.md) the operator accepted closing pre-existing overlapping Pi sessions before first approval. `PiBinds` and managed durable intent now allow that exact direct nested mount without emitting a linked workflow hint. `MountApproval` pins the saved identities and holds the registry shared lock so revocation cannot race the checked admission; a legitimate `git worktree move` invalidates the held selection and a fresh lookup accepts the new registered path. These are prerequisites, not the full admission fence. The [Mac nested-bind probe](../commit/qualification/nested-git-mac.md) isolates direct directory-location protection and content writes across two dummy-file mounts. Four fake-CLI controls passed. The operator reported `EBUSY` when moving the nested directory, writes reaching the host from both containers, and both exact IDs removed, with the expected final success line. The artifacts are in `/Users/anton/pithos-nested-run.mqfmmsax` on the host. The full report is not accessible from the development session, so this is a successful operator-attested probe, not independently inspected container evidence. Coordinating outstanding/proposed host binds and the locking/creation boundary is still required. Static inventory and lookup tests alone do not prove this. The read-only review also identified a broader existing issue with writable auxiliary bind names in concurrent launches. Do not enable either new shared Git mount on these tests alone. No live permissions were created. Revoking a grant cannot remove a bind from an already-created container.

**Admission storage experiment (not enabled):** `src/worktree_trust/admission.rs` records complete proposed host bind inventories and saved source identities under the permission-store lock. An unresolved intent survives its local owner. The storage tests cover both enrollment orders, moved sources, interrupted directory publication, exact-ID settlement on the original daemon, retry after lock/observation errors, and the separate marker and receipt deletion barriers. A plain-launch experiment successfully recorded an intent before a fake Docker spawn and settled it via its private ID receipt. Review found that applying this mechanism to all ordinary launches before recovery and migration are implemented would add new filesystem restrictions, contention and unresolvable global capacity failures. The mandatory launcher wiring was removed; the storage and layout tests remain. The final focused checks passed: 25 worktree-trust library tests, 43 CLI tests, 12 web-search CLI tests and two trust CLI tests, including refusal to activate the unqualified admission ledger on ordinary launches. A broader test invocation timed out in the managed Pi suite; it is not a complete managed regression result.

**Accepted upgrade boundary (ADR 0015):** existing Pithos containers started before admission tracking are not represented by the new records. Inspecting today's Docker context does not establish closure of those on other selections. The operator accepted a one-time confirmation that older Pithos sessions have closed, their remaining containers have been removed, and older launchers will no longer be used, in addition to checking actual current-engine inventory. Any permission saved by the preparation-only build must still pass complete first-enrollment admission before becoming usable. No recurring setup or Docker restart.

**Transition groundwork:** `src/worktree_trust/transition.rs` now resolves a stable effective-account home, independent of Docker selection or process HOME overrides. A read-only shared directory lock can coexist across inactive launches but excludes a first activation transaction. The separate direct child `.pithos-worktree-admission-v1` is protected from planned bind sources; malformed activation markers are refused, and no production writer exists. Review found that requiring a private `.config` layout and strict ancestor permissions even in inactive mode would regress ordinary users. The gate now avoids `.config` entirely and relaxes the strict ancestor checks when inactive; activation and active state still require stable trusted ancestors. A re-review identified a remaining compatibility choice: the common lock uses the effective account's OS-record home, not process `HOME`. That login home must exist, be readable, user-owned and not group/other-writable even before activation. Earlier plain runs could use a separate valid `HOME` when the login home did not meet those requirements. The operator accepted this prerequisite in [ADR 0016](adr/0016-stable-account-home-for-worktree-admission.md). The launcher reports it explicitly and the README and changelog describe the compatibility change. The preparation registry remains HOME-scoped and is not an active authority. Ordinary plain and managed owner chains hold inactive gates, including browser helpers and session migration. Current launchers still refuse an active marker and still supply no shared Git mount. The preparation-only HOME resolver also recognizes legitimate symlinked homes. Settlement queries now occur outside the global store lock and revalidate the same intent and receipt before deletion. The plain final bind inventory now includes its late browser and search files; managed Pi's explicit bind plan drives argument rendering, root exclusion and both expected inspection inventories. Standalone version extraction and host-guard owners also hold the gate. Latest full serial library run passed 386 tests with one ignored; two later plan tests and the 36-case managed Pi, eight-case browser CLI and 12-case web-search CLI suites passed after the plan refactor. The earlier parallel library run had two failures that passed in isolation and serially. Named-volume and full helper inventory qualification, restart-time recovery, first-enrollment publication, active create/start ownership and real-host qualification remain required. The actual gate and account-root behavior on macOS still need qualification.

**Recovery groundwork after ADR 0016:** the active registry reader now opens a separate account-home namespace and rejects preparation-only v2 approval records, even if they are present in that namespace. There is still no activation writer or production shared-Git admission. Mount-intent scans no longer reject a launch merely because more than 256 unrelated claims remain; each record is validated as it is read. The intent inode holds a local owner lock. Each new reservation records an explicit durable prepared state, which must change to creating before any Docker create request. A released prepared claim can be settled without Docker; a missing state or an interrupted create cannot. Once the trusted owner has recorded the exact returned full ID, owner-loss recovery can check absence on the original selection and daemon. It cannot become a fresh launch owner. These storage APIs do not themselves establish actual Docker creation, local child closure or mount identity. They are tested in generated fixtures and have not yet been connected to either launcher. The latest serial library run passed 396 tests with one ignored; the earlier same-slice CLI, managed Docker, broker host, web-search and trust integration run passed 96 tests. An independent reviewer run did not complete, so these results are not a completed independent review. No real Docker CLI or socket is available in the development session.

**Active permission and Pi plan implementation:** an already active namespace now has explicit consent preparation, grant and revocation APIs using v3 records. Pi selection and durable reservation use the same exclusive store transaction, reusing the independently checked registration from the preparation registry implementation. The reserved Pi owner holds that transaction through confirmed exact-ID creation and comparison of the configured and effective bind lists. A completed reservation returns the normal local owner; abandonment or failed inspection retains its claim for recovery but does not authorize start. Ordinary admission cannot add the approved external Git bind or the nested primary plan. Persisted trusted plans preserve the approved Git directory's location even after revocation: untrust itself need not close sessions, but an incompatible overlapping ordinary primary launch remains refused until those outstanding mounts are settled. The host Docker owner must still obtain real inspected inventories, retain its transition gate, and settle only on exact original-engine absence. Review identified recovery-handle loss on verification failure and incorrect rollback of a replaced receipt on a sync failure. Both were corrected and independently re-reviewed without remaining findings in that slice. A live owner can retry the same receipt durability barrier, but a recovered owner cannot begin creation. Managed Docker now supplies the frozen mount origin using its existing selection/daemon checks, and its resource schema records an optional exact admission claim (required for shared Git). Normal inactive managed intent serialization is unchanged. The latest serial library suite passed 405 tests with one ignored; managed Docker (29), managed Pi (36), and trust CLI (3) all passed. These are offline tests. The earlier real Mac prototypes already used split create/start and checked the inventories; they do not establish production launcher admission. The next integration uses the managed owner's bounded create, observation, interactive attach and exact-ID cleanup mechanisms, then the corresponding plain owner and mount-bearing helpers. Neither production launcher consumes active permissions or publishes activation yet.

**Managed split-create lifecycle (active fixtures only):** the final managed Pi plan now feeds the same renderer and admission inventory. When an active fixture supplies a permission, the plan includes only the selected workspace and approved common directory, plus its existing auxiliary binds. Before reservation, both writable sources must exclude host controls, installed executables and private auxiliary paths. The owner publishes its resource manifest and account-wide claim before one bounded `docker create`, records the exact returned ID, compares configured and effective inventories, and only then authorizes exact-ID `docker start -ai`. Docker CLI v29.0.0 source confirms that [create](https://github.com/docker/cli/blob/v29.0.0/cli/command/container/create.go) uses the shared [option parser](https://github.com/docker/cli/blob/v29.0.0/cli/command/container/opts.go), which sets the attached-stdin fields for `-it`; this is source evidence, not live engine qualification. The create client and interactive client have separate durable closure barriers. The owner settles the claim after original-engine exact-ID removal, separately from recording removal in the managed manifest. Revocation does not release an outstanding bind.

The offline tests use generated granted primary/linked and ungranted linked checkouts, the actual final mount renderer, six auxiliary binds and a recording fake engine with independent configured/effective inventories. An isolated real local PTY exercises the interactive child, not a Docker daemon. Failure cases cover cancellation before create/start, positive pre-exec failure, unknown IDs, inventory disagreement, owner-free prepared state, queued resource recovery, lock contention, receipt/manifest publication gaps, final settlement retry and released-owner recovery. Independent reviews found control-path exclusion and recovery gaps; the corrections were checked in subsequent focused reviews, with no findings in the final narrow follow-up. Live one-shot create and pre-exec evidence survives failed writes without replaying execution. Released PREPARED records can relinquish their overlap reservation while retaining the positive receipt for a possible manifest association; live owners, CREATING, confirmed-ID and missing-receipt states are retained. A verified empty interrupted parent-directory initialization does not block subsequent reservations. The runtime can reopen the same poisoned manifest on explicit cleanup retry. Actual active holder startup/teardown is not tested: the host guard remains gated inactive, as does the managed constructor. The last serial library run passed 424 tests (one ignored); managed Docker and Pi passed 29 and 37 tests respectively. Immediately before the final small initialization/guard fixes, broker host (10), managed probes (20), managed services (21), and trust CLI (3) also passed. No production activation, real Docker create, or live repository enrollment occurred.

**Next plain owner:** keep the ordinary inactive launch and legacy home completion unchanged. An independent read-only design review recommends resolving the selected Docker CLI's actual local Unix context, including Desktop's named/default contexts, then freezing the executable/socket selection and checking the daemon before and after evidence-producing calls. Do not impose the broker's static private config or clear the normal CLI's environment. A new plain owner needs an explicit Pi-versus-raw classification, one typed complete bind/volume plan, exact create/inspect/attach evidence and independent durable local-closure recovery. A name-only home completion check cannot settle active claims. Preserve raw command, TTY, status, detach, search and browser semantics; named-volume and implicit-image mount checks are also required before activating the helper paths. The remaining dynamic control-source protections, home-use recovery and all-helper coverage must precede the first activation writer. Actual local Unix selection, Desktop alias handling, split launch semantics and supported filesystem identities still require qualification. No additional product decision has been made.

**Plain admission candidate (offline only):** `src/docker/selection/plain.rs` asks the ordinary Docker CLI for its selected context twice, using its captured environment and config location. The candidate freezes a trusted executable and local Unix endpoint, uses explicit `--host` and `--config`, and retains ordinary preferences and credential-helper environment. An endpoint alias is kept when safe to use; canonical fallback must not change an endpoint-specific proxy profile. A read-only query brackets its result with original-daemon checks, including failed queries with confirmed client closure. An observed selection change permanently disqualifies the live owner. The candidate does not rewrite configuration or switch the ordinary launcher to managed broker policy. Tests exercise local socket and CLI doubles, not actual Docker context precedence or transport.

`src/docker/run/active_mounts.rs` builds one explicit mount plan for admission, create argv and both inspection inventories. Normal Pi is identified from the host launch target; a raw command does not obtain a shared Git mount even if it executes Pi. Both take the fenced create transaction. The plan checks the account namespace and writable overlaps with private controls and auxiliary sources. It also checks the named home volume's local driver, options and mountpoint separately. Same-path binds retain the original CSV quoting and consistency defaults, including paths containing commas and quotes. Both configured and effective mount objects must match; extra or inconsistent fields, legacy mounts, unexpected image volumes and missing home volume are refused. The active create renderer shares its nonmount options with the ordinary run renderer, but uses a full immutable image ID, an exact claim label, no auto-remove and an explicit no-restart policy. The [Docker CLI mount parser](https://github.com/docker/cli/blob/v29.0.0/opts/mount.go), [effective mount fields](https://github.com/docker/cli/blob/v29.0.0/vendor/github.com/moby/moby/api/types/container/container.go) and [Moby structured-mount parser](https://github.com/moby/moby/blob/v28.5.1/volume/mounts/linux_parser.go) informed the checks; they do not qualify Docker Desktop or all supported engine versions.

The latest offline suite passed 439 serial library tests with one Docker-dependent test ignored and 76 focused integrations (browser CLI 8, CLI 43, Docker selection 10, web-search CLI 12, trust CLI 3). Independent reviews identified differences in credential-helper environment, proxy-field handling, TLS fixtures, same-path quoting and effective inspection shape; those were corrected with focused regression tests. The follow-up review found no Medium or higher findings in this slice and noted one legacy path-spelling discrepancy, now corrected and tested: Docker argv keeps the canonical workspace spelling even for an equivalent supplied path with a trailing separator. The new plan and selection remain dormant. A plain owner must still bind the plan to the selected engine, bracket creation with actual home-volume and full image/config observations, preserve positive local lifecycle evidence, attach and remove only the exact ID, and coordinate home use and helper lifetimes. The inactive launch path continues to use ordinary `docker run` and legacy home completion. No production admission or activation writer is enabled.

**Plain final-consumer owner (offline, prepared-helper fixtures only):**
`src/worktree_trust/plain_run.rs` adds a private per-claim record and owner
lock. It associates the original engine, immutable image, exact holder,
container name and home volume with the admission claim. Prepared/create-open,
created-and-locally-closed, attach-open, locally-closed and removed are distinct
states. Mount settlement and home settlement have separate durable barriers.
A reopened record cannot authorize a new create or attach. Protected home
markers use the exact claim and pinned lease-directory/file identities; broker
bulk recovery refuses these markers before clearing any legacy debt. Exact
marker deletion on restart requires the same trusted parent policy, the
exclusive home lease and positive associated consumer closure. A released
owner lock is not proof of closure.

`src/docker/run/active_owner.rs` connects those records to the ordinary local
CLI selection and complete mount plan. It resolves an immutable image, checks
the prepared holder and home volume, and records the home association before
one bounded create request. A positively returned full ID and local create
closure precede inspection of the actual container configuration and both
mount inventories. A complete successful response with a warning still
records the ID even if launch is refused. Failed association, receipt or state
publication retains the live evidence for a cleanup-only retry. No second
create or attach is authorized by a durability retry.

After fresh engine, source, home and configuration checks, the live owner
records the attach barrier and starts the exact ID with `docker start -ai`.
The owner retains its interactive child, local exit report and terminal
restoration responsibility until closure is proved. An isolated real PTY test
checks an exit status of 17 and retries a failed closure publication without
another start. The fake engine then reports a still-running consumer, which
retains both debts despite the local client's closure. Only after a stopped
exact-ID observation does the owner issue non-forced removal and independently
confirm absence on the original daemon. A lost removal reply can be reconciled
by that observation; an uncertain removal is not blindly replayed. Mount
settlement precedes exact home deletion, which also requires the caller to
establish closure of any associated helper home consumers. The test fixture
has no such extra consumers. Positive no-exec settlement and both removal/home
publication retries are exercised separately.

Independent storage and creation reviews identified trusted-parent recovery
parity, loss of a home association on failed publication and loss of a known
ID on create warnings. Those corrections passed focused regressions and
follow-up static reviews. The live-owner review then found three closure and recovery gaps: an eventual
successful reap with an earlier wait error, an uncertain attach barrier that
could change the durable phase during removal, and a consumed reservation
handle after final admission verification failure. Focused regression tests
failed on each original implementation and passed after retaining the finished
report, reconciling the durable phase before removal, and recovering the exact
cleanup-only admission claim. The serial library suite passed 459 tests with
one ignored. Eight focused integration suites passed 157 tests (browser CLI 8,
CLI 43, Docker selection 10, home lease 17, legacy home lease 35, managed
Docker 29, web-search CLI 12, trust CLI 3); managed Pi passed another 37.
The final scoped review of the three live-owner corrections found no findings.

**Released-owner recovery groundwork:** an independent design handoff maps
remaining recovery and helper creation owners. A reopened run's durable
Prepared or CreateOpen state plus a positive PREPARED receipt can establish
no-exec. An exact recovered full-ID receipt can fill the create-closure record
gap, but cannot fill a lost AttachOpen barrier or restore launch authority.
The new storage tests cover the released prepared sweep and the gap between
the two create barriers, unknown creation, confirmed creation and lost attach.
A recovered positive no-exec run can associate its existing exact protected
home marker while holding the exclusive lease through publication. It will
not initialize missing files or deem a missing/partial marker closed. Version
1 records cannot mark home complete without a marker reference, even if the
mount debt is successfully settled. The five plain record tests passed after
focused RED/GREEN checks. The latest serial library suite passed 461 tests
with one ignored; home lease (17), legacy home lease (35) and trust CLI (3)
passed again. Independent review found a gap in the pre-rename association
retry: it could publish the saved reference outside the exclusive lease.
The corrected retry reacquires the lease and validates exactly the same
marker before publication. A new pre-rename failure regression checks refusal
while a sibling holds a live lease and preservation of its marker. It failed
before the correction and passed afterwards; the follow-up static review
found no findings. The final serial library run also passed 461 tests with
one ignored.

**Reopened plain final-consumer cleanup (offline):** a separate cleanup-only
owner now opens the exact run record under its lifetime lock. It does not
rebuild a launch plan or create or attach a container. Positive prepared and
confirmed-create evidence can repair startup gaps, but a lost create or
attach outcome still retains debt. The live and reopened owners share the
exact stopped-container removal path. `RemovalOpen` is durable before the
first removal command; a reopened uncertain attempt only observes the
original engine and exact ID, never repeats that command. A live or recovered
owner rechecks its durable full-ID receipt before removal. Missing or
contradictory receipt evidence cannot establish settlement. Mount settlement
and home completion remain separate, with exact home marker association and
independent proof of helper closure still required. An independent review
found stale receipt evidence could be used before removal; the corrected
receipt check and live/reopened regression passed. The follow-up review found
no findings. All 23 active plain-owner tests passed.

**Helper admission groundwork (offline):** ordinary reservations now hold the
account transaction through the creation and inventory checks even when the
host-bind list is deliberately empty. The same typed mount plan renders and
checks structured binds, local option-free named volumes, legacy tmpfs and
explicit structured tmpfs masks for declared image volumes. No implicit or
anonymous image mount is accepted. Plain and managed final Pi creation use
this plan; managed creation independently checks the actual volume metadata
before and after create. The inactive renderers remain unchanged. The three
new mount-plan tests, five retained plain-plan tests, and managed inventory
mismatch fixtures passed. The scoped review found no actionable defects;
actual engine inspection shapes still need host qualification.

Active home leases now derive from the protected account namespace, not
process `HOME`. Shared and exclusive uses have distinct durable marker classes
and exact references. A released exclusive owner's outstanding marker still
blocks shared admission; released shared debt blocks exclusive admission.
Only exact positive consumer settlement clears protected debt. Plain-run
records cannot redirect the lease namespace or claim an exclusive marker.
This is the interlock primitive, not yet integration with actual managed
home preparation or every helper consumer.

The account-wide intent record now requires an immutable host-control
projection. It rejects writable binds overlapping either the supplied or
resolved control routes in both admission orders, even across different
engine selections. Saved identities preserve the exclusion when names move.
A missing control path retains its relative missing suffix and the identity
of its deepest existing parent, without excluding unrelated siblings. In
addition to saved names, active creation rechecks the original identities
before external work. The ordinary final Pi and managed Pi reservation paths
record their currently known engine, process-home, private auxiliary and
manifest controls. The active home lease root is already inside the namespace
excluded from every bind. The managed owner rechecks the original engine
and admitted identities after its durable attach barrier, before dispatch.

Independent review identified two material gaps: released exclusive debt
could admit a shared home consumer, and a materialized missing control could
lose its anchored relative location after the parent moved. Both regressions
failed before the corrections and passed afterwards. The record decoder also
rejects inconsistent named/resolved missing suffixes. Follow-up static review
found no remaining material defect in these primitives or the managed full
mount-plan confirmation, but did not approve production activation. The
managed fixture now uses the same final reservation assembly and checks the
saved bind projection and control names. All 18 active managed Pi tests
passed; the combined serial library suite passed 481 tests with one ignored.
Focused integration suites passed 235 tests (home lease 17, legacy home lease
35, managed Docker 29, managed probes 20, managed services 21, web-search CLI
12, trust CLI 3, browser CLI 8, CLI 43, Docker selection 10, managed Pi 37).

**Fixed managed helper owners (active fixtures only):** the existing Account,
Home, Provision and Credential wrappers now dispatch through a split
create/inspect/start path under active policy. Each reserves the complete
mount inventory and captures its current controls, including an intentionally
empty host-bind plan for Account, read-only home inspection without copy-up,
writable provisioning with copy-up, and the exact read-only credential file.
The request manifest stores the immutable helper claim separately from the
request digest. Both configured and effective inventories and independent
named-volume metadata must match. Source and origin checks are repeated
after durable create and start barriers. Existing inactive wrappers use
their original renderer and cleanup path.

Local create and start closure are separate. The managed owner retains the
actual supervisor report and exact association across late reaping, failed
origin observation, and uncertain publication. Recovery can then publish
positive facts and remove an exact stopped container, never start it. Both
fixed helpers and managed Pi now use an exact receipt check, a durable removal
barrier and a non-forced full-ID removal. A live owner may retain proof that
removal was never dispatched through observation or command-preparation
failure; it consumes that proof before attempting execution. An unknown
removal outcome is only reobserved. The reopened process cannot reconstruct
live pre-dispatch proof. The two scoped recovery reviews found positive-ID
and pre-dispatch evidence loss; the corrected regressions passed, including
budget expiry after the durable barrier. The final review found no remaining
material defect in this slice. This does not yet extend home/control lifetime
ownership to the operations before or after these probes.

**Guard groundwork (offline):** the noninteractive supervisor can now own a
bounded finite stdin payload, write it nonblockingly while draining both
outputs, or hold an empty pipe open until an explicit EOF request. The latter
has no runtime deadline while held; EOF starts a finite deadline that cannot
be extended by another request. Reports distinguish local input delivery
from actual process closure. Input storage is capped, Debug is redacted, and
setup failures or unresolved reap retain the child. The null-stdin default
and foreground interactive child are unchanged. Local child tests cover
large delivery, pipe closure, deadlines, cancellation, setup failure, explicit
EOF, unrelated-child inheritance and actual late reap.

The dormant guard plans render immutable-image holder and rules-helper
creates with the existing fixed role policies, explicit claim identity, no
implicit image mounts, and independently observed network identity. The
holder has no mounts; the rules helper retains bare `/run` tmpfs. Created
and running inspections check role policy, inventories and the selected
network/alias; inspection alone does not authorize a consumer. The plan
preserves actual plain default/hostname/host-gateway and managed
bridge/private gateway and named-network forms. The Docker CLI v29.0.0
[option parser](https://raw.githubusercontent.com/docker/cli/v29.0.0/cli/command/container/opts.go)
confirms the attach/StdinOnce, bare tmpfs and configured endpoint input forms;
real engine inspection and EOF behavior are still unqualified. Independent
full-argument and inspection fixtures cover these planned forms; follow-up
review closed the contradictory created endpoint and fixture-independence
findings. The combined serial library suite passed 509 tests with one ignored.
The focused integration run passed 174 tests (managed Docker 29, managed Pi
37, managed probes 20, managed services 21, lifecycle 16, CLI 43, browser CLI
8) before the final isolated guard endpoint/fixture correction; the full
library suite was rerun afterwards.

**Guard pair and plain final-consumer association (active fixtures only):**
the fixed-role guard now has a retained live owner and cleanup-only reopened
owner. Its private record shares the per-claim directory/storage machinery
with the plain lifecycle. Holder and rules helper have independent admission
claims and exact create receipts; no recovered phase authorizes start. The
owner resolves the image by immutable ID and network by name/full ID, uses
bounded clients for discovery, rules input and the existing host canary, and
requires a healthy held client plus exact running holder before linking a
consumer. Readiness is one-use and invalidation is sticky, including after a
link or failed preparation. Local process ownership is not a health proof.
The rules helper must positively close and settle before a consumer link;
consumer mount settlement precedes holder EOF, actual reap, exact stopped-ID
removal and guard settlement. Live pre-exec removal failure can retry, while a
reopened removal-open record can only reobserve absence.

The guarded plain candidate transfers the account gate and guard only after
preparation succeeds, checks both durable associations around create and
attach barriers, and polls the holder during real local interactive polling.
A failed holder check stops consumer startup; live invalidation during attach
requests consumer shutdown without releasing the holder. Guard and home
settlement remain separate from consumer mount settlement. Reopened plain
cleanup cannot infer holder local closure from a daemon observation. Generated
fixtures cover normal create/removal, ordinary preparation error retaining an
actual shared account flock, precreate refusal, real local PTY cancellation,
and positive vs lost durable holder closure before home recovery. The fake
engine supplies mount and network observations; this is not real Docker
qualification. Independent review accepted the narrow plain correction.

**Managed guard association groundwork (offline):** the manifest can record
one pre-consumer Pi guard debt even when no Pi row exists, then link the exact
Pi mount claim, holder claim/ID, run, request and original selection. A v2
manifest requires this debt; the unchanged v1 format omits it. Terminal
success/failure/cancellation and release require separate guard settlement.
A missing initialized manifest cannot be recreated just because its journal
is empty. The guard verifies both exact durable parent snapshots under the
retained lease; final no-spawn/removed identity cannot be rewritten. The
borrowed managed engine adapter reuses the original frozen selection checks,
identity digest and validated daemon response, bounded control supervisor and
query budget. Its raw ID reply comes from a fresh validated observation.
Tests exercise the parent association with a real local supervised fake guard
pair, independent mount-closure facts, stale evidence refusal and the engine
adapter (including changed daemon observation with restored original identity).
Reviews closed the scoped journal/manifest and guard lifetime findings. The
combined serial library suite passed 528 tests with one ignored; the final
isolated adapter regression was strengthened and rerun. Focused integrations
passed 152 tests: managed Docker 29, managed Pi 37, managed probes 20, managed
services 21, journal 27, resources 2 and lifecycle 16.

**Actual managed Pi guard dispatch (active fixtures only):** the final Pi
launcher now keeps a prospective/live/reopened guard owner in the original
ManagedDocker handle. It publishes exact pre-parent debt before holder work,
then independently observes image/network, creates holder and rules, and
establishes the existing canary proof. The final admitted Pi row links its
own mount claim before create. Both dispatch barriers require fresh live
guard and source evidence; the runtime polls actual held-client health and
requests shutdown on loss. Reconciliation retains pre-parent failures and
unknown creates, distinguishes failed initial debt publication from a
published association, and settles an exact locally closed/removed Pi's
claim before holder EOF/reap/removal and separate guard debt settlement.
Reopened guard records are cleanup-only. The actual guard removal call is
charged to the existing managed cleanup budget before consuming dispatch
permission; malformed prospective parents refuse before creating a guard
record. Guard loss retains a distinct nonzero runtime exit disposition even
if the interactive client exits cleanly when asked to stop. Existing final
OS-signal precedence remains unchanged.

Generated clients test unknown vs confirmed pre-parent create, failed debt
publication/reopen, invalid request, expired removal budget and positive
unissued retry. The actual final dispatcher executes a cancelled attach and
real local foreground PTY success/loss cases, including the actual runtime
poll/cleanup path with a zero-exiting client after holder loss. Earlier
probe success and a scratch runtime lease are supplied as fixture facts;
this is neither active home admission nor supported-host Docker qualification.
The scoped review findings were corrected and the follow-up approved only
this dormant owner. Final serial library tests: 530 pass, one ignored.
The earlier actual-wiring integration run passed 162 tests (the preceding
152 targets plus broker host 10), before the final review corrections.

**Detached browser groundwork (offline):** the next concrete owner is the
managed headless Chromium sidecar. Its typed plan contains exactly one
read-only server file bind, the existing `/tmp` tmpfs policy, no named volumes
and no implicit image-volume authority. The manifest retains v1/v2 readers
and writers, adding v3 typed Browser/Pi guard entries with an explicit
expected-kind list. Losing either pre-parent entry cannot silently shrink
the recorded obligations. Exact parent claim/kind/origin checks, independent
settlement and the guard's saved-parent verification apply to both kinds.
The private sibling-admission predicate checks only durable browser facts;
actual detached start/health/live holder proof must precede its use. Open
siblings must use the same original selection and daemon. Active Pi also
checks its owned run network's saved full ID and labels, and compares that ID
with the guard's independently selected network before preparing the holder.
Unsupported legacy container starts and guard starts explicitly refuse in
active fixtures. Outstanding Browser guard debt cannot yet be reconciled by
the Pi owner. Reviews corrected the v3 lost-individual-entry gap; actual
browser dispatch is not implemented. Latest serial library suite: 535 pass,
one ignored; focused managed Pi, services, Docker, journal and resources
integrations: 116 pass.

**Actual detached Browser owner (active fixtures only):** the managed guard
map now retains owners by exact holder claim and typed parent kind. Saved
parent debt must match the original retained association before linking or
verification. Until live sibling admission is available, any retained owner
blocks a new guard, including unpublished association failures. The actual
headless Chromium dispatcher uses the selected image, confirmed owned
network ID, exact private-profile file, typed mount plan, ordinary receipt
and separate finite create and detached-start clients. The active observation
checks both inventories, IPC/device policy, no extra volumes and actual
running health. A closed start client is not a stopped service. Cleanup uses
an independent durable stop barrier, exact original ID/receipt, one bounded
stop attempt, then a nonforced removal and independent mount settlement
before holder EOF, guard debt, journal completion and network removal.
Uncertain stop is observation-only even after reopening; a subsequently
observed stopped container can be removed. Local create/start reports survive
closure publication failure for cleanup, never replay. Generated fixture
coverage includes successful detached lifetime, failed/unknown start, unknown
create ID, inconsistent mounts, retained real local clients and stop-noeffect.
Reviews approved the scoped routing/inspection and actual dispatcher after
corrections. Serial library suite: 541 pass, one ignored; related managed
services/probes/journal/resources integrations: 70 pass. A combined live
Browser+Pi admission and runtime is still not wired or qualified.

**Combined Browser and Pi runtime (active fixtures only):** a fresh
successful detached start retains its exact admission receipt and live
owner, separate from the guard's parent debt. Sibling admission checks the
saved record, current original engine/network, exact receipt and source
identities, running healthy sidecar and live holder before the narrow durable
exception. This proof is invalidated permanently by a failed observation,
including the independently selected network during guard preparation. The
interactive Pi verifies its sibling again before and after the attach
barrier, outside the create transaction; both local guards are polled during
Pi creation and runtime. Cleanup retires live proof, settles Pi then Browser,
retries a positively never-dispatched prospective debt only after sibling
closure, and removes the network last. Generated real local PTY/runtime
fixtures cover both services together, Browser holder loss causing nonzero
exit despite Pi's clean signal exit, cancellation and failed Pi debt
publication/reopen. Reviews corrected fresh receipt and sticky network
observation gaps; scoped corrections approved. Pre-correction broad suite:
543 library pass/1 ignored, 117 integrations; focused corrections passed.
Local all-target warning-denying Clippy passed after warning repairs.

**Actual Postgres owner and Postgres–Pi admission (active fixtures only):**
Postgres uses the existing fixed non-root service contract, no host binds or
named volumes, and complete structured tmpfs masks over its exact declared
image volumes plus socket directory and `/tmp`. The host-read env file is
an independently verified private control, with the selected database,
PGDATA, password and connection-limit policy rechecked around creation and
start; secret values are not persisted in the manifest. The actual split
create/start clients, exact receipt, local-reap and separate stop/removal
barriers retain original ownership on uncertain results. Stopped OOM exits
remain removable; they do not count as running startup. Manifest v4 preserves
v1–v3 readers and records each expected Pi, Browser and Postgres guard debt
independently. The durable sibling predicate requires the exact set, while
fresh Postgres proof additionally retains successful detached-start evidence,
private env, exact original engine/network and current running/guard state.
Pi checks this before guard reservation and around the attach barrier without
nesting admission transactions. The earlier Browser–Pi path uses the same
strict proof check. Shared engine-observation failures invalidate both live
proofs permanently. Actual local PTY tests cover Postgres and Pi success and
holder loss, independent closure and runtime release of Postgres files.
Scoped reviews approved the standalone owner, OOM cleanup and sticky
invalidation corrections. Latest broad suite before the last narrow
correction: 556 library pass/1 ignored; afterward 107 focused integrations
pass, both observation regressions and all-target warning-denying Clippy
pass.

**Combined Postgres, Browser and Pi (active fixtures only):** actual
Browser dispatch now accepts only an already positively started Postgres
sibling, then actual Pi dispatch checks the exact retained pair. Full sibling
proof runs before guard and parent reservations, outside the held create
transaction, and around each detached start/interactive attach barrier.
Under transaction the current parent's exact policy and local held guards
are checked. Browser promotion rechecks Postgres after observing healthy
Browser; failed original-engine observations invalidate retained proofs even
through the borrowed guard adapter. Independent fixture IDs/claims cover
all three parents, three holder/rules pairs and one network. Actual local
PTY runtime covers triple success and each preceding holder loss (exit 1),
parent-before-holder closure, network removal, and Postgres env/credential
cleanup. It still uses synthetic earlier fixed-probe admissions, scratch
home lease and private fixture Browser files, not full active home admission
or actual BrowserFiles runtime ownership. Additional failures cover all six
Browser sibling observations, Pi parent/attach boundaries, unpublished
Browser/Pi debt retry after predecessor closure, and uncertain Browser stop
with no replay or early Postgres release. A normal triple reconciliation
exhausted the previous 128-call cap; after a narrowly increased 192-call cap
for triple guarded ownership, it completed in 167 calls, with the same 32s
scheduling deadline. Review found no Medium+ issues; two narrow sticky-proof
and phase-coverage observations were corrected and approved. Full library
suite afterward: 564 pass/1 ignored (including the initial App shape test).
Inactive managed services, resources and journal integrations: 50 pass.
Local all-target warning-denying Clippy passes.

**Repeatable App groundwork (offline):** the active App policy has a complete
zero-bind/zero-volume plan with only its existing fixed `/tmp` tmpfs. It
requires explicit effective mounts and declared volume observations, strict
noninteractive process/namespace/resource policy and current state; ordinary
stopped OOM exits remain removable. Manifest v5 preserves every previous
singleton debt including settled history and introduces exact per-request
App debts with a separate ordered kind/request/holder-claim list. Repeated
App lifetimes can settle by exact association without another lifetime's
kind-only lookup or erasing pre-parent debt. Legacy App serialization omits
the optional claim, and v1–v4 remain accepted with their original schema.
Actual holder/parent record association is exercised for all four kinds.
Existing reconciliation refuses unresolved App debts until an actual owner
exists; active App builds refuse before stage creation or Docker dispatch.
Focused tests: 21 resource tests, exact guard association, active App mount
shape/refusals; inactive services/journal/resources/build/runtime/managed
Docker integrations pass (97 combined). Review corrected missing effective
inventory evidence; the narrow correction and unsupported build gate were
approved.

**Repeatable standalone App owner (active fixtures only):** a fixture-issued
immutable App image now uses its own complete zero-bind plan, durable create
receipt, real finite detached start client, and independent holder/rules pair.
The active path rechecks the original engine, exact owned network, image,
container shape, guard and receipt around the create/start barriers. Status
and bounded logs require current exact receipt and original engine evidence.
One outstanding App is allowed; a second request is refused until the first
mount and guard claims and journal settle. Two sequential App requests with
the same logical alias have distinct IDs and claims; stopping the old App
leaves the new lifetime untouched. Targeted stop uses the existing one-attempt
stop/removal barriers and leaves the run network intact. Run reconciliation
settles exact App claims (including never-dispatched pre-parent debt) before
network removal. Tests cover lost create ID/start response, unhealthy App,
deferred finite clients, uncertain stop, and missing guard/receipt evidence.
Reopen refuses two open App lifetimes. Review found a removed no-spawn row
published before a directory-sync failure could strand retained startup
closure; targeted stop now retires matching closure before mount settlement,
including reopened rows, without consuming later-lifetime evidence. The
correction and tests were approved. The full library suite before that narrow
correction passed 574 tests / 1 ignored; two focused correction tests, 97
inactive journal/services/build/runtime/managed Docker/resources integrations,
and all-target warning-denying Clippy passed afterward. Reopening remains
cleanup-only; no new start is authorized by persisted records. Active App
admission beside live Pi/Browser/Postgres, authenticated API integration and
build-stage ownership remained outside this standalone slice. Active build
still refuses early.

**Repeatable App with attached Pi (active fixtures only):** a separate App
receipt slot avoids borrowing the interactive Pi receipt, even after an
uncertain targeted stop. The actual split Pi attach records fresh local
start-dispatch proof only after successful `InteractiveChild::start`; it is
not reconstructed from an open manifest row. App admission allows exactly
one positively attached Pi on the same owned network (or standalone), checks
the exact saved predecessor, live holder, current receipt/source, original
engine and running container before guard/parent reservation and around the
start/readiness barriers. It leaves the Pi row/receipt and holder untouched
through independent repeated App start/status/log/stop. Full reconciliation
settles App before Pi, then network; a prospective unpublished App guard
retries publication only after predecessors close. A failed original-engine,
network, receipt or running-shape observation invalidates live proof rather
than reviving it when the observation returns. The ready loop polls its
actual original Pi before each active App request and reaps retained finite
App clients even with no requests. Review found that a retained faulted
interactive flight can still return Running; the gate now requires healthy
attachment after poll, retires admission on wait/stopping faults and retains
real reap evidence. Generated PTY tests cover lower-grant refusal, direct
workspace request dispatch with fixture-only immutable image, active build
refusal, repeated lifetimes, uncertain stop, prospective debt, rejected
saved-only/late/stale proofs, actual local exit while daemon still runs,
quiet Ready-loop finite-client reap and independent App-holder loss (exit 1).
A full suite before the wait-fault correction passed 577 / 1 ignored;
21-mode PTY aggregate and focused wait-fault/refusal/quiet-reap corrections
pass; warning-denying Clippy passes. API tests exercise the actual request
handler, not authenticated transport. PG/Browser coexistence is explicitly
refused until its exact preceding-owner path is implemented. :36 review
found the wait-fault issue; :37 confirmed its correction with one quiet-loop
coverage comment, addressed by a test-only read observation before the stop
request. No new production admission or build is enabled.

**App with its live Pi, Postgres and Browser predecessors (active fixtures
only):** the exact App predecessor predicate now checks all supplied durable
parent debts on the owned network, with fresh independent live observations
of each configured predecessor before admission and around App start and
promotion. The detached-only configuration without Pi remains refused. The
full group and both single-detached-service subsets independently run two
successive App lifetimes, with targeted stop/log/status and byte-identical
preceding rows/receipts. Full cleanup orders App, Pi, Browser, Postgres, then
network. The four-parent cleanup needed 221 observations/calls in the
generated fixture; the previous three-parent limit failed at 192. The limit
is 256 for four unsettled durable/retained owners, 192 for three, 128 otherwise,
with the same 32-second scheduling deadline. Reopened saved snapshots count
only outstanding debts, not prior settled App history. Each single-service
subset needed 167 calls; budget-selection checks on the reopened snapshot
without retained claims confirm its limit. The tests also isolate failed PG
parent and post-readiness observations, failed Browser post-start-barrier
observation, and prospective App debt publication failure; all retain
independent cleanup authority and reject later launch attempts. Review :38
found no Medium or higher issues; its Low recovered-budget test gap is covered
by the reopened snapshot checks. Full serial library suite: 578 pass, one
ignored (982.79s), 102 focused integrations and all-target warning-denying
Clippy pass. Generated clients/PTYs only; authenticated HTTP composition and
active build stages remain unqualified. Production admission remains off.

**Authenticated App API (generated host-side fixtures):** the active
four-owner PTY fixture now binds a real ephemeral IPv4 loopback endpoint
before creating its original Pi credential. Its actual runtime owns that
listener, credential, child, manifest, earlier service owners and shared
shutdown token. The unchanged authenticated HTTP dispatch accepts normal
status and workspace App operations, refuses missing authentication and the
lower managed-Pi grant, and refuses active build before touching the private
staging root. The App image is issued only by the test fixture, but still
passes the exact image verification path. Tests establish complete running
and stopped status/log response tuples, repeated run-ID current-status
response and old stop-response replay, a second concurrent run refusal,
two independent sequential lifetimes and unchanged predecessor rows and
receipt bytes. A refused request leaves the manifest and generated
non-observation-dispatch trace unchanged. A separate delayed finite client
receives the existing 503 App gate, then settles through quiet ready-loop
polls before targeted stop. Actual holder loss closes the runtime with exit
1 instead of 0. Normal and loss runs close their listener, remove every
fixture container/network and release credential and PG files. Review :40
found no Medium or higher findings; its two Low assertion gaps were
addressed by complete response-tuple checks and recording dispatch before
wrapper command refusal. All three corrected socket modes pass (42.32s,
27.95s, 42.93s); the complete 31-mode PTY aggregate passed before the final
assertion refinements (534.71s). 44 focused API/runtime/build/service
integrations and final warning-denying Clippy pass. No public route or
workspace-grant contract changed. This qualifies host-side authenticated
composition, not actual container reachability/credential binds, image
builds, complete home admission or real Docker execution.

**Local App staging (generated fixtures, no client dispatch):** a distinct
v3 local-control record shares the existing account admission transaction and
streamed inventory with v2 container intents. It reserves the actual existing
private staging root and offline selected executable, socket, config and other
host controls before selection validation or creating a fresh private child.
The existing bounded App snapshot copies input into that child; a generated
fixture also verifies a private frozen config copy. The local receipt protocol
has separate prepared, open, not-created and cleaned states; container
recovery cannot interpret it. Exact positive local removal and root sync
precede terminal receipt publication and intent deletion; receipt cleanup is
separate. Released owners and missing receipts do not settle claims. Generated
checks cover both admission orders, compatible read-only/unrelated uses,
unchanged parent claims, distinct supplied/resolved aliases, cancellation,
invalid input and uncertain open/cleanup barriers. The staging wrapper retains
the same live cleanup owner on registry contention before creation and after
copying, rather than dropping its positive evidence. The initial review
found this owner-loss issue and a missing supplied-alias assertion; the
follow-up approved both corrections with no findings. The initial full serial
library suite passed 585 tests with one ignored (1152s); all eight final local
stage checks, the active-build refusal, nine inactive App build integrations
and all-target warning-denying Clippy pass after the contention correction.
No Docker client or preliminary daemon query is dispatched by this seam.
The public active App build still refuses before staging. Staging-root
provisioning before this seam, actual client/descendant/builder consumers and
recovery after owner loss are not qualified by these checks.

**Local finite App client (generated fixtures only):** the test-only client
handoff adds a separate one-shot durable `app-stage-client-open-v1` barrier
before a single dispatch. Staging-only cleanup cannot cross it, even after a
failed barrier publication. The concrete generated client uses the existing
build command renderer and real finite supervisor; it verifies the recorded
barrier, staged external recipe/ignore and context paths, config/buildx paths
and working directory before waiting for the test's release. The separate
fixture slot retains the exact stage and the observed start failure or actual
terminal child report. It fences all other build entry points during its
lifetime, even after the local handles settle. Tests require explicit
same-owner settlement and preserve disjoint container claims; they cover
lock contention, terminal publication failure, failed barrier publication,
cancellation, changed frozen selection, changed private stage policy and
positive pre-exec failure. Actual nonzero exit, cancellation, deadline and
setup faults retain the child until it reaps; a simulated wait fault retains
an actual unresolved child until later real reap, with the wait error intact.
Full serial library suite: 590 pass, one ignored (1240.60s), and 116 focused
integrations before the final test-only lane guard corrections. The initial
client review identified the need to reserve the shared build supervisor past
reap and test the independent stage-policy recheck; the follow-up approved the
corrections with no findings. The final 12 local-stage/client checks, active
build refusal and all-target warning-denying Clippy pass. Production has no
fixture dispatch slot or client-open producer.
This establishes only local ownership for the known single-consumer fixture.
A real builder/plugin/daemon or another descendant may still consume stage
files after the CLI exits; the local report is not proof of such closure and
no image or App-run authority is issued from this exercise.

**Prepared managed home association (generated fixture):** the actual runtime
uses a protected exclusive account-wide home marker instead of its legacy
process-HOME lease in the restricted test-only active lane. Under the existing
run manifest/journal lease it publishes a bounded `managed-home-v1.json`
attachment: Prepared before acquisition, Held with the exact exclusive marker
reference, ConsumersClosed only after positive local/consumer closure, and
Complete after exact marker deletion durability. The attachment binds the
run, pinned manifest directory, actual volume, account home, independent claim
and original engine. No receipt reconstructs admission or allows a released
owner to settle. Tests cover live and released shared debt, live and released
exclusive debt, compatible other volumes, wrong marker/class/origin/receipt,
missing initialized state, and same-owner publication and deletion retries.
The initial prepared-only review found that an invalid association prevented
local query reaping and listener closure, and that an existing run could be
rewritten by generic journal recovery before fresh-only rejection. The
corrections close and reap local owners without granting durable cleanup and
reject nonempty manifests under the initialization directory lease. The
follow-up approved this prepared-only increment with no findings. Existing
legacy home behavior remains unchanged. Active missing-volume creation is
also refused before the unjournaled volume-create call; existing-volume
Provision and ordinary provisioning retain their current paths. The prepared
increment does not establish actual final Pi or early broker control coverage.

**Managed fixed-probe home lifetime (generated fixture):** the actual
runtime now exercises existing-volume Provision (copy-up), Account, Home and
Credential through their real finite create/start clients and independent
mount receipts. The fixture starts from a fresh manifest, not synthetic
success rows. All four probes carry the same Held home association through
exact origin/volume checks and the actual create/start dispatch barriers;
the saved row, Running journal record and live exclusive marker must match.
The fixed-only scope still refuses final Pi. Cleanup requires actual
client reap, original-ID removal, mount settlement and confirmed successful
reconciliation before private-file cleanup and exact home completion. Tests
retain the marker after deferred real clients, unknown create ID (even after
empty observation), uncertain removal without replay, receipt loss and
failed reconciliation. The fixed-consumer review found a missing last-barrier
home check and a search refusal outside the cleanup transition. Both are
corrected and the follow-up approved with no findings. Barrier fault tests
disable the generated CLI's own marker assertion to verify that the actual
Rust dispatcher refuses create/start. Full serial library suite: 608 pass,
one ignored (1093.52s) before the final barrier/refusal corrections. Final
13 runtime tests, six receipt tests, ten low-level fixed tests, the missing
volume refusal, 143 focused integrations and all-target warning-denying
Clippy pass after those corrections. The later guarded Pi increment below
also preserves an independent automatic cleanup deadline for each fixed
probe. Earlier manifest/control provisioning, active live-manifest repair and
released-owner recovery remain separate requirements.

**Managed guarded Pi home lifetime (generated fixture):** a separately
selected test-only scope extends the same retained exclusive home association
from runtime construction through the four actual fixed probes, the real
local guard holder/rules clients and final Pi create and interactive attach.
The fixture starts with an existing supported volume and preselected
adapter, not synthetic successful probe rows. The exact home receipt, live
marker, origin, guard debt and parent row are checked at the relevant
reservation, publication and dispatch boundaries. Independent mount and
home claims survive uncertainty. Cleanup settles the actual Pi report,
original-ID removal and mount claim before holder EOF, guard removal and
home completion. Only Complete exposes the terminal result.

The reviews found gaps in guard/parent publication checks, reconciliation
while home evidence was invalid, report-publication timing, bounded local
guard drain and the independent fixed-probe cleanup deadline. These were
corrected and the final follow-up approved the scoped increment. Generated
fault cases verify refusal before guard create, attach and rules work,
parent publication/link, Pi create/attach and removal dispatch. They also
verify real local reaping with invalid association, retained terminal report,
observed removal without replay, holder closure after mount settlement,
sticky failure on home/guard loss and same-owner cleanup after exact receipt
restoration. An expired startup-budget regression now confirms successful
fixed-probe cleanup gets its own allowance. The final full serial library
suite passed 611 tests with one ignored (1349.41s), including the expanded
47-mode PTY aggregate; all-target warning-denying Clippy passed. Earlier
focused regression covered 128 integrations. No real Docker was invoked.
This does not qualify earlier host preparation, optional services, active
manifest reopening, released-owner recovery or production launch admission.

**Early broker preparation fence:** ordinary broker preparation now acquires
the inactive transition gate before provisioning private state or discovering
Docker (including the generated private Desktop config). The same gate moves
from the prepared inputs to the actual managed adapter. Standalone state
provision and selection wrappers are fenced too. Preparation preserves prior
ordinary validation order; successful state creation followed by selection
failure still retains the run evidence. Generated account fixtures verify
that active policy and transition contention refuse before state creation,
that the prepared inputs and retained pre-lease failure owner hold the gate,
and that failed preparation and dropping a settled owner release it. The
review found no blocking defect; its suggested actual-start failure test is
now covered. Two focused tests, 79 ordinary integration tests and all-target
warning-denying Clippy pass. No active producer or native Mac config claim.

**Prepared broker control reservation (generated fixture):** a separate v4
`broker-controls-v1` control-only record shares the account registry and
streamed inventory with v2 mount and v3 App stage records. It reserves
bounded original/resolved paths, including absent planned private state
paths, before any use. Both writable bind admission orders conflict across
engine selections; compatible local owners, read-only binds and unrelated
workspaces remain possible. The retained owner can positively finish a
never-used reservation, with terminal publication, intent deletion durability
and receipt cleanup kept separate. Dropping it or losing a receipt does not
permit mount recovery or ordinary sweep adoption. Generated tests cover both
orders, canonical typed records, historical planned-path protection,
contention and publication/deletion faults, and inconsistent live settlement
evidence. The review found no blocking defect; its recommended negative
settlement-evidence test is included. Five focused tests, the earlier 74
trust tests and warning-denying Clippy pass. At this stage the primitive had
no open, provisioning, selection, dispatch or production producer.

**Actual broker state provisioning (generated fixture):** the existing
`HostRunState` directory creation and synchronization path now has a
restricted active fixture entry. It requires the retained broker-control
reservation before the first private directory mutation. OPEN is durable
before the operation is allowed; the owner checks the exact account and
receipt, expected original controls and pinned directories for each step.
Only the next reserved stable directory can be created or checked as already
existing. A new directory may materialize only the next missing canonical
prefix, with its own observed identity and unchanged ancestors. The owner
holds an exact pending operation, admits one fresh run directory followed by
its matching fresh manifest directory, and permits a new run name only after
an actual run-name collision before successful creation. Manifest failure
retains the new run and original evidence, without replay or settlement.
After the actual provisioning and sync sequence completes, explicit
provisioning-only settlement preserves every directory. The immutable original
record remains outstanding until terminal publication and intent deletion.
No-use settlement cannot follow OPEN; uncertain operation or publication
outcomes remain outstanding. Review :24's operation-kind and deterministic
collision findings were corrected; review :26 approved the scoped change.
Eight broker-control tests, six state tests (three actual active fixture
cases), 31 ordinary host integration tests and warning-denying Clippy pass.
This exercises local directory provisioning, not discovery, client dispatch,
or durable protection of moved newly materialized identities for a live
consumer. Before admitting clients, the preparation must retain a second
exact materialized control claim alongside the original historical one.

**Early HostInputs state preparation (generated fixture):** a test-only
entry uses the actual managed-Pi grant, captured process HOME and project
validation, with a separate effective-account gate. A shared read-only
candidate selection step preserves the first supplied Docker executable,
socket and config names; ordinary discovery retains its original ordering.
The shared broker state layout, selected names and resolved routes, config
file names, dynamic process-HOME controls and installed executable are
reserved before the real state provisioner runs. The owner keeps the original
snapshot and planned controls, checks them before and after provisioning,
and returns the same gate and owner on any failure after reservation. This
fixture supports canonical paths, anchored absent suffixes and direct
absolute aliases; uncovered alias chains refuse. The Desktop planner also
keeps both plugin directory/file names and rejects nonregular plugin leaves.
The actual fixture verifies conflicts in both orders, denied/forged inputs,
changed selection before any state write, successful provisioning-only
closure and retained ownership on uncertain OPEN. Review :27 identified a
Desktop leaf planning gap; its generated RED/GREEN correction was approved
by :28. Three focused host/selection tests, 78 trust tests, 70 ordinary host
and selection integrations, 14 managed-home runtime tests, six home receipt
tests, 12 local stage tests and warning-denying Clippy pass. The Desktop
helper test is generated on Linux, not native Mac qualification. Actual
protected discovery, generated config writes, exact materialized claim
publication and runtime transfer remained open at this stage.

**Protected read-only broker discovery (generated fixture):** the actual
managed selection validator now returns a retained, sticky frozen-path and
config-content proof in the preparation-only lane. Existing ordinary
selection ordering and generated config handling are unchanged. The same
OPEN control owner consumes an eligible discovery attempt before fallible
checks, binds the actual selected named/resolved control set before
validation, and refuses alternative closure or replay after any attempt.
The coordinator's observed plan drift invalidates the proof too, not just
changes observed by the lower-level verifier. Actual empty/default and
explicit static config selection is covered, including aliases, invalid
config contents, a changed earlier candidate, a mismatched state-only
owner and original-route restoration. Discovery-only closure is explicit
and retries only the same terminal durability operation. The fixture proves
no selected client invocation. Review :29's three attempt/sticky/coverage
findings each failed a focused regression before correction and were
approved by :30. Full serial library before those corrections: 628 passed,
one ignored (1215.75s, including the 47-mode PTY aggregate). Final focused
host/proof/control/selection cases, 51 ordinary plus 56 additional CLI,
runtime and probe integrations, 14 runtime-home tests and warning-denying
Clippy pass. Generated Desktop config creation is still refused in this
lane. At that stage there was no materialized companion or runnable adapter.

**Materialized broker control pair (generated fixture):** after real
read-only discovery, the same retained owner may publish a second immutable
v4 control-only claim in the existing account registry. The original locked
marker and historical missing-path routes remain unchanged. Under the active
account transaction, the owner verifies its actual acknowledged current
snapshots and pinned directories, adds the exact exclusive run and manifest
identities, rechecks competing reservations, and publishes a distinct locked
PREPARED companion. The pair protects both old names and actual materialized
identities, including after a generated run or manifest directory is moved.
No second registry, container receipt, Git pin or client authority is added.

A projection attempt is one-shot. An uncertain publication without an exact
retained companion cannot close or fall back to discovery-only settlement.
A retained acknowledged pair can close only through the no-client preparation
path: verify the exact pair and selection, settle the never-used companion,
then the original OPEN owner. Retry each owner's known terminal/deletion
barrier without republishing either claim. Maintenance-only receipt cleanup
pending is reported separately from uncertain intent deletion. Run evidence
is preserved. Review :31 found no implementation defect; its two coverage
suggestions are now exercised: full independently calculated companion
projection (all routes/identities/missing suffixes), both admission orders,
released-pair refusal, both publication, terminal and marker sync barriers,
missing receipt and aggregate receipt-cleanup outcomes. The combined host
fixture, 78 trust tests, earlier 60 ordinary integrations, focused home and
stage regression checks and warning-denying Clippy pass. The pair has no
runtime dispatch authority or released-owner recovery.

**Protected generated config operation (generated fixture):** the shared
ordinary Desktop writer now distinguishes an exclusive newly created file
by its retained handle from an existing file that was left untouched. The
separate test-only protected discovery path authorizes exactly the planned
private broker config directory and `config.json`, under the retained OPEN
owner and selected control set. It acknowledges only the exact new file or
unchanged prior identity, checks the exact bounded generated contents and
private regular single-link file, syncs file and directory, and updates
only the permitted materialization. A failed attempt retains the control
claim and cannot be repeated or settled as provision-only. The final frozen
selection and owner check the config again; the materialized companion
carries the acknowledged generated file identity. The original claim is
unchanged. Ordinary discovery keeps its existing renderer and selection
behavior. Review :32 identified one redundant unbounded content read in
protected discovery; the protected path now uses only bounded content
checks, and requires an empty default directory when no entry is generated.
Review :33 approved the correction. Linux fixture coverage includes actual
exclusive creation, existing-file preservation, mismatched bytes, repeated
operation refusal, exact projection and explicit paired closure. Four
selection tests, the combined host fixture, 51 ordinary integrations,
78 trust tests, six state tests and warning-denying Clippy pass. The native
macOS generated-discovery fixture is present but not executed here. No
client dispatch, runtime handoff or activation is authorized by this work.

**Actual managed adapter custody (generated, no client):** the successful
paired preparation now consumes its original gate, frozen selection, exact
state and both control claims into the existing actual `ManagedDocker`.
The ordinary inactive constructor and this test-only transfer share only
non-spawning initialization and field assembly. There is no refreeze or
second gate. Fallible initialization and exact validation precede the move;
a refusal returns the whole original preparation for explicit handling.
The sealed preparation-only handle exposes only immutable selection/state
observations and explicit paired closure, not a raw adapter, query, runtime
or dispatch API. Initial closure rechecks the captured plan and original
proof; observed drift stays invalid. Closing retries use the retained pair's
existing terminal/deletion protocol. Review :35 approved this slice.
Eleven generated subprocess modes exercise default and explicit static
config, invalid limits, incomplete discovery, missing receipt, terminal,
deletion and receipt sync outcomes, config and plan drift, and released
owner retention. The test checks both exact live lock owners, unchanged
marker bytes and receipts, continuous gate ownership, preserved run/manifest
evidence and no selected-client invocation. The final fixture, 26 focused
regressions, 102 integration tests and warning-denying Clippy pass. No
runtime begin, manifest, credential or managed-home acquisition has been
introduced. The next boundary needs a separate durable client-use barrier
for the exact pair before any actual client can be admitted.

**Paired client-use barrier (sealed generated fixture, no dispatch):**
the same preparation-only owner can now consume one barrier attempt for
the fixed-probe fixture scope. It verifies the captured plan, frozen proof,
exact pair and acknowledged run, then monotonically replaces the original
OPEN receipt with one bounded record linking both exact claims, run ID and
fixed fixture scope. The companion remains the immutable nested projection,
not independent dispatch authority. Both the pair and selection must still
verify before the barrier is acknowledged. Attempted or uncertain publication
cannot be repeated or closed as ordinary preparation. The still-sealed owner
has a separate positive no-dispatch closure: recognize only the exact old or
new receipt allowed by the retained publication state, sync it, verify the
pair, settle the never-used companion first and then the original. Existing
known terminal/deletion retries and receipt-maintenance outcomes are reused.
No client or runtime API is exposed, including after barrier acknowledgement;
no released-owner recovery interprets the record as fresh authority. Review
:36 found no blocking defect and one coverage gap, now exercised for the
original-side terminal, deletion and receipt sync failures. A separate
lower-level test checks final-validation refusal after publication. The final
23-mode custody fixture and nine local-control tests pass, including
prepublication and postrename failures, missing receipt repair, sticky
plan drift, both halves of settlement and released-owner retention. Earlier
78 trust, four selection, 14 runtime-home and 71 integration tests and final
warning-denying Clippy also pass. Actual fixed-runtime handoff and live
consumer closure remain separate work; native macOS and real Docker remain
unqualified here.

**Retained project binding (generated-only):** before reserving controls,
protected preparation now retains the actual validated workspace directory
with a pinned identity, effective host identity, project name and ordinary
project-derived volume. The exact binding moves with the same custody into
the sealed managed adapter. The narrowly defined fixed fixture project
eligibility (volume sessions, empty toolchains and no other options) is not
client or runtime admission. Other validated projects can complete no-client
preparation but cannot arm this fixed fixture scope. The captured workspace
and plan are rechecked before state work, discovery, transfer, barrier and
initial closure. Review :38 found that observed early drift could be lost
before the frozen proof existed; an irreversible retained plan flag now
prevents renewed discovery, while exact provision-only closure remains
available. Review :39 approved the correction after RED/GREEN coverage of
actual provisioned pre-discovery drift and restoration. The final 26-mode
custody fixture, full host preparation fixture, nine controls, two prior
inactive-gate tests and warning-denying Clippy pass. At that stage no generated
executable provenance or runtime entry had been qualified.

**Sealed fixed-runtime entry preparation (generated-only):** a private
fixture generator owns one literal finite info-only client, its exact
read-only executable handle and local socket listener. Its proof matches the
actual frozen executable/socket identities and bounded exact client bytes;
it does not rely on an environment switch or arbitrary supplied command.
The actual `BrokerRuntime` entry preparation consumes one eligible attempt
from acknowledged linked custody, checks the retained project, original
frozen plan and exact pair, fixture provenance, offline endpoint,
cancellation and fresh run/manifest directories. It derives the setup from
the actual retained state and project, with the fixed fixture image and no
Pi command, optional services or host ports. Success owns this immutable
setup, sealed adapter, fixture and listener; refusal returns the original
sealed owner and fixture and closes the listener. No replay after a consumed
attempt, including after restoration. Both remain non-dispatchable, with only
explicit positive no-dispatch settlement; no manifest, credential, home
association or runtime has been created here. Review :40 found no blocking
defect; its provenance coverage suggestion is now exercised with same-path
content changes and same-bytes replacement identity, as well as distinct
fixtures and listener closure. Final 32-mode custody and independent
fixture tests, 79 trust, 14 runtime-home, 60 ordinary integration tests
and warning-denying Clippy pass. Actual finite client ownership, live pair
checks and runtime construction/teardown remain the next distinct boundary.

**Remaining activation requirements:** qualify real App builder, plugin and
descendant/daemon context consumption and closure tied to the exact attempt;
local CLI reap alone is insufficient. Cover browser/profile, search,
image/versions/migration and early broker preparation, including all
home-consumer associations. Complete the active plain launcher preparation, including
associated helpers and its early/late control lifetime. Capture actual host control paths
before earlier discovery/provisioning and protect them through later cleanup,
not just the final container's lifetime; retain original executable naming
routes and intermediate aliases where required. Use the existing admission
transaction, receipts, and lifetime owners rather than a new generic launcher.
Unsupported builders and Docker selections must not fall back to ordinary
policy. Qualify actual local Unix CLI, Docker Desktop and Docker inspection
behavior before activation. The production launchers still require inactive
policy; no real Docker launch, live trust grant or activation writer was
enabled.

## Environment and limits

- Git 2.39.5, Linux arm64 Pi container.
- The initial baseline used Pi 1.6.0 and Guild 0.16.0, matching the
  original `.pithos` pins. The inspection and companion-source tests did
  not modify installed package files. The post-cutover development session
  uses Pi 1.6.0, Guild 0.17.0, Atlas 0.11.2, Plan 0.7.1 and Telos 0.8.0.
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

### Verified companion release and local cutover

The reviewed removal was prepared as a temporary, untracked handoff patch
against `pithos-kit` commit `f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f`.
It removed Guild's commit implementation, registration, skill and metadata,
moved behavior coverage to Pithos, and updated the Atlas catalog and migration
guidance. Guild's own Plan/delegation safety, TDD, unrelated Clio commits and
historical migration records were preserved. A clean archive of the pinned
revision accepted the patch and reproduced all 18 changed paths byte-for-byte
(or deleted them as intended). The patch's SHA-256 was
`e4b28ce64779d3bfae77d69aded384e4d8c4eeb321499a875c1fa0bed7110919`.

Both public companion release tags, `pithos-kit.guild-v0.17.0` and
`pithos-kit.atlas-v0.11.2`, resolve to
[`e9c29f6b5ed49c72c30374a46f3bd5591e934197`](https://github.com/anton-kochev/pithos-kit/tree/e9c29f6b5ed49c72c30374a46f3bd5591e934197).
Comparison of the released source against the 18 prepared changes confirmed
identical implementation, test and removal changes, with only release
version, documentation and generated catalog updates. All 89 installed Guild
files and 25 installed Atlas files matched the tagged source byte-for-byte.
The temporary local handoff patch has therefore been removed. The full
companion suites were not rerun against the release during this verification;
the earlier prepared-source results remain recorded above.

The development checkout now pins these companion releases. The installed
launcher and all six bundle files match the Pithos migration commit `2f3cbb6`.
The following checks passed against the updated installation:

- All 51 local workflow and launcher tests.
- All 34 actual Pi 1.6.0 runtime tests across Node and Bun, with installed
  Guild 0.17.0 and Plan 0.7.1.
- Two additional offline probes using the actual installed launcher and
  `/opt/pithos-commit`, with Guild 0.17.0, Atlas 0.11.2, Plan 0.7.1 and
  Telos 0.8.0. Each runtime found exactly one Pithos-owned command, tool and
  skill across startup and reload, handled both help paths, and restored
  tool selection on Plan exit.

These are local runtime checks with isolated homes and no model requests.
They do not replace the human-approved ordinary-clone and real plain/managed
host fixture checks below. The coordinated upgrade and rollback requirements
remain in the Pithos README and Unreleased changelog.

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
and managed image cache keys therefore change when the bundle changes. Tests
and the test manifest are excluded from the bundle.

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
Pi version floor was imposed. Companion integration, package pins and the
rebuilt development image are now verified as described above. The real
current-cohort host fixture results are recorded below. Automatic legacy
compatibility is not required.

## WT-02H host qualification runner

Use a host with Docker, Git, Python 3.9+ and the actual Pithos launcher, not
the current Pi container. A repeatable host acceptance runner is available
in [`commit/qualification/host_baseline.py`](../commit/qualification/host_baseline.py).
From the Pithos source checkout, on the host:

```sh
cargo build --locked --target-dir "$HOME/.cache/pithos-dev-target"
python3 commit/qualification/host_baseline.py \
  --pithos "$HOME/.cache/pithos-dev-target/debug/pithos"
```

The runner creates a new private fixture under the host home (choose another
Docker-shared parent with `--parent`), containing a synthetic ordinary clone,
a primary repository and two linked worktrees on `feature-a` and `feature-b`.
It never copies user repositories, staged data or credentials. Each checkout
gets a fresh distinct basename; the runner refuses any existing fixture home
volume. Use the normal Pithos launch guards, not a nested Docker workaround.
The runner refuses `PITHOS_REPO` resource overrides so the image's native
workflow is tested. The plain launcher uses UID/GID `501:20`, while managed
home admission requires the host's effective IDs. Because this fixture reuses
the same home across both modes, the runner requires the matching host ID
pair before creating anything. It does not modify account IDs or permissions.
It selects one local Docker socket explicitly for both
launch paths and its own read-only Docker observations, refuses an ambient
`DOCKER_CONTEXT`, and checks that the executable, socket and daemon identity
remain stable. No global Docker context or setting is changed. Review and
trust only the synthetic project's observer extension if Pi requests project
trust. Ordinary-clone commits need your normal provider login in the
fixture's new home. The same ordinary home is reused for the second mode.

For both plain `pithos` and `pithos --broker=workspace`, the runner prints the
commands to enter and checks the resulting evidence. By default it runs all
steps. Use repeatable `--step` options to select individual checks, such as
`--step plain-approve --step managed-plan`. Each invocation creates a fresh
fixture; it never resumes or alters a previous fixture. A successful step
gets a `*-verified.json` marker after the host checks and human attestation.
The final `completed.json` lists only the selected steps, not a global GO.
If a step fails, preserve its evidence and select only the unfinished steps
in a new run. Use `/login` and `/model` before an ordinary commit if the new
Pi home has no working model configured.

1. In the ordinary clone, the separate `plain-plan` and `managed-plan` steps
   check `/commit` and skill help, Plan entry, a reload while Plan is active,
   refusal both before and after reload, and Plan exit without publishing
   when Pi asks. The separate `plain-decline` and `managed-decline` steps
   decline a commit of an already staged hunk. Both checks verify that the
   branch, staged entries and flags, both diffs and working files remain
   unchanged. Both raw indexes are retained; an index-byte change without a
   staged-content change is reported separately, not claimed to be
   byte-identical. No hook may run.
2. Restart the same clone and approve exactly the requested full message and
   staged file. The host verifies the exact parent, tree, message, target ref,
   remaining edits and both normal hooks (`plain-approve`, `managed-approve`).
   If both approval steps are selected, the second launch mode uses a fresh
   partial hunk and preserves the first mode's remaining changes. A standalone
   managed step uses the initial partial hunk. All test
   commits after the synthetic seed require human approval inside Pi.
3. Launch each linked fixture, record `git status --short`, metadata path
   resolution, the original `.git` pointer and actual mount points visible
   inside Pi. In the migrated workflow, `/commit` must refuse before staging
   or confirmation. A launch failure, missing report or home-lock error is
   not accepted as the missing-metadata diagnostic. After exit, the host
   compares all fixture refs, raw indexes, common Git metadata, staged/unstaged
   diffs and working contents exactly. The known `.pi/` runtime artifacts and
   two generated `.pithos.d` files are excluded from the synthetic fixture's
   unrelated-work comparison. The working-file inventory reads the checkout
   directly, so even files matching Git ignore rules remain part of the
   comparison.

The runner records actual launcher exit status and checks for remaining
fixture volume consumers on the selected Docker daemon before reading
post-launch reports or Git state. Host Git inspection uses only the generated
fixture's verified metadata paths, with command-local hooks/fsmonitor and
host-wide ignore/attribute files disabled. This does not change the repository
config or normal hooks in Pi. Changed
registration, config, directory identity, or redirected metadata files cause
refusal. This is test-fixture isolation after the launches have settled, not a
production concurrent worktree validation contract.

The observer is fixture-local and read-only apart from its report. It records
actual Pi/Git/runtime versions, selected command/tool/skill and companion
source paths, active tools, session startup/reload events, Plan state, and
controlled commit results. The expected event sequence requires the real
reload while Plan is active and the commit attempt only after Plan exit.
It does not register another commit tool, simulate approval, or change resource selection.
These observations are baseline evidence, not trusted host approval or a
substitute for host-side mount/authorization checks in the later GO gate.
Evidence remains in the printed fixture directory's `evidence/` subdirectory,
including failures and partial runs. No automatic retry, repository reset or
volume deletion. Fresh homes can contain provider credentials if you log in;
review the evidence before sharing it, and handle fixture cleanup separately.

The default fixture pins Pi 1.6.0, Guild 0.17.0, Atlas 0.11.2, Plan 0.7.1 and
Telos 0.8.0. The previously agreed historical, pre-transfer baseline can be
run separately with `--legacy --pithos /path/to/pre-migration/pithos`, using
Guild 0.16.0 and its matching companion pins. Never use the new Pithos binary
with those legacy pins; no mixed-owner support is implied.

Local verification of the runner: 24 offline Python tests passed, using
synthetic Git repositories and representative runtime/daemon report data.
The actual installed Pi launcher also loaded the fixture observer in isolated
offline Node and Bun print processes with the current four companion packages.
A separate real Node TUI process exercised the built-in `/reload` while Plan
was active and the actual Exit without publishing chooser. Its startup/reload
events, Plan state, selected companion resources, tool restoration and Git
snapshots matched expectations, without changing fixture Git state or asking
for a commit/model turn. The 51 existing commit-extension tests also passed.
These are local checks, not real Docker or human approval evidence. Historical
Guild 0.16.0 was not rerun in this environment. The runner correctly refuses
in the current container, where Docker is unavailable.

### Partial macOS host evidence

Four current-cohort attempts were supplied by the user. Attempts 2 and 4
used the same recorded Pithos executable digest and Docker Desktop daemon.
Attempt 2 passed the recorded plain-session startup, Plan entry, actual reload,
Plan exit and tool-restoration checks, with an unchanged raw index and working
state. Attempt 4 recorded one exact-message `create_commit` cancellation,
with unchanged staged entries, flags, diffs, hooks and working files; raw
index bytes changed. The original combined step rejected the incomplete
sequence in both attempts. Their human attestation files are absent, so
confirm the displayed help/refusals and decline with the operator rather than
claiming full acceptance. No successful commit or linked launch was recorded.
The independently selectable runner allowed the remaining checks without
repeating the recorded plain Plan and cancellation sequences.

### Real macOS host evidence — remaining eight steps

The user completed all eight selected steps and answered yes to every human
attestation. Evidence copied to `.pi/worktree-baseline-evidence-5/` was
independently rechecked using the runner's verification functions, not just
its completion marker. All eight exit statuses, event sequences, native
resource sources, Git snapshots, commit results and human records passed.
The manifest digest is
`cae676fe6cd3100d22fd60665dcf080b33f7118fccdf37107ca4dfc01ae7bf03`.
The recorded binary SHA-256 is
`ac511c07fd8e5c192aa4d491a41fdac2acb7ea459a4ae7644b0bd019f12ecfb1`,
matching attempts 2 and 4 on the same Docker Desktop daemon. Host: macOS
26.6.2 arm64, Docker 29.10.1 (Linux containers), Pithos 0.35.2 development
build, Pi 1.6.0 on Node 24.23.0, container Git 2.39.5, migrated companion pins.

| Step | Independently verified result |
| --- | --- |
| `plain-approve` | Commit `9295769e9a03a3b5175f2f47e1b727f204a7380a` has the exact approved single parent, staged tree `0c4dedb2338344d1d1fde56b6adde0cba88d5c96` and message. Both hooks ran exactly once. Remaining edits and index entries preserved. |
| `managed-plan` | Native commit tool removed while Plan active, including actual reload; normal selection restored on exit. Unchanged raw index and Git state. |
| `managed-decline` | Exact-message cancellation, staged entries/flags, diffs, hooks and working files unchanged. Raw index bytes refreshed. |
| `managed-approve` | Commit `6f1eb5658a4b9473b2950720445218423dddfd45` has the exact approved single parent, staged tree `207762dccd8784b8f1f5fc647717de9cd38aaee4` and message. Both hooks ran exactly once; partial/unrelated changes from both modes preserved. |
| `plain-api-a`, `plain-api-b`, `managed-api-a`, `managed-api-b` | Actual workspace mounts and original linked pointers present; external metadata unavailable. Git status exited 128 with the expected missing-repository diagnostic. `/commit` refused before staging/confirmation. All four fixture repository snapshots, including common metadata and raw indexes, matched exactly for every launch. |

The real current-cohort Mac baseline now has both successful human-approved
ordinary commit launches, recorded Plan and cancellation behavior in both
modes, managed help/refusal/decline attestations, and all four linked
metadata-failure launches. The supplemental plain UI checks did not add a
completed observation: evidence 6.1 stops after `normal` and a reload;
6.2 duplicates the eight-step evidence 5. The user directed continuation.
The exact plain-session help/refusal and declined-dialog attestations remain
unconfirmed; do not claim the additional checks passed. The core current
host baseline and ownership transfer are sufficient to proceed with the
private-staging learning work, without repeating the successful checks.
Historical pre-transfer real-host testing was not performed; the old
source/automated baseline remains recorded above. This evidence does not
establish Linux host qualification, linked-worktree publication or independent
host-owned consent. Production host writes remain NO GO; later WT-10
Linux/macOS linked-commit qualification is still required.

## WT-03 private staging: settled-fixture experiment

`commit/qualification/private_staging.py` and `test_private_staging.py`
extend the original scratch experiment using the same synthetic fixture
builder as the real host baseline. They have no production launcher hook,
public host endpoint or user-repository input. The test owns the generated
repositories and controls when source writers can run.

The experiment gets the approved source anchor from fixture setup, checks
the expected primary/worktree layout, exact forward/reverse registration,
recorded directory identities and named branch, then records the host Git
state. It initializes new private metadata, copies the recorded object files
and exact index bytes (not hard links), checks their contents, and creates
only the captured branch/parent in the private Git directory. Source config,
hooks, worktree registration and unrelated refs are not copied. Explicit Git
paths bind the selected fixture checkout to the private index/object store.
Host Git inspection uses the restricted synthetic fixture configuration.
Before returning the private view, the experiment checks object integrity
with private `git fsck`, compares the Git views, compares source state again,
and refuses observed changes. On failure it discards only its newly created
synthetic scratch directory. The private copy is not a production
atomic snapshot: this comparison is valid evidence for the controlled
fixture, not a lock against arbitrary concurrent writers or path changes.

All six local Git checks passed:

- Private status, unstaged and cached diffs, index entries/flags and staged
  tree match the source with a partially staged file. Staging the remaining
  hunk changes only private metadata; all four real fixture snapshots match
  exactly. Copied object files have equal bytes and distinct identities.
- Temporarily hiding the synthetic common Git directory does not affect the
  private view, including staged-only blobs and further private staging.
  Restoring it leaves all source snapshots identical.
- Two private views stage concurrently, producing different trees with no
  source changes. A later normal staging operation in the other real
  worktree leaves the private views and first worktree index unchanged.
- A changed forward registration is refused before private metadata exists.
- A controlled normal staging operation in the other worktree during copy
  changes the shared snapshot, causing refusal. The operation's intentional
  change is not rolled back and the first worktree's index remains intact.
  The incomplete private copy is discarded.
- A fixture repack leaves committed history in packed objects. The independent
  private copy reads both that history and a staged-only blob not reachable
  from the parent tree. Private `git fsck` passes and all source snapshots
  match.

This establishes isolation *after a successful settled capture* and
conservative refusal of the observed changes. It does not establish a
consistent source capture while arbitrary host Git writers run, production
path admission, actual Docker mounting of a private view, or host commit
authority. Before/after digests alone are not an atomic capture guarantee.
The supported snapshot mechanism and practical repository limits remain
open; WT-03 is not complete on this evidence alone.

### Remaining capture decision

Read-only architecture review agreed that a before/after fingerprint is a
change detector, not a coherent capture transaction. Git's
[`worktree lock`](https://git-scm.com/docs/git-worktree/2.19.2) protects the
registration from ordinary pruning, moving and removal; it does not provide
an index/ref snapshot. [`update-ref`](https://git-scm.com/docs/git-update-ref)
can check and lock reference updates, but its transaction is not a reader
transaction over HEAD, index, repository policy and registration. Even the
ref documentation warns concurrent readers may observe a subset of updates.

A qualified point-in-time filesystem snapshot could provide stable bytes,
but its availability, permissions and single-volume assumptions on both
platforms are unproved. It may still capture an incomplete logical Git
operation. A short protected logical capture of the selected target's
registration, HEAD, branch and index is another candidate. It would not need
to freeze unrelated worktrees if their changes cannot affect those anchors;
immutable Git object closure can be validated independently. No existing
cross-platform provider or native-Git exclusion contract has been established.
A Pithos lease is cooperative and cannot itself exclude native Git writers.
The fixture copy is therefore not a production candidate as-is.

A further local experiment on Git 2.39.5 used only a generated fixture:
held the selected worktree's temporary `index.lock` and a prepared
verify-only reference transaction for its branch/parent. Native `git add`
and a reference update on that target refused on the held locks; staging in
the other worktree succeeded. Aborting the transaction and removing only the
fixture-owned index lock left the first branch, raw index, staged/unstaged
state and working files unchanged. No commit was created. This demonstrates
selected normal Git lock cooperation, not a complete protected capture.
Registration, symbolic HEAD, repository policy, incomplete operations and
crash recovery are not settled by those two locks. The Mac baseline recorded
host Git 2.54.0; supported host-version and lock semantics still need proof.

[ADR 0005](adr/0005-temporary-locks-for-linked-commits.md) accepts short
Git-compatible locks for the selected target without a separate prompt.
The protection and recovery mechanism is not proved. In a separate disposable
linked worktree on Git 2.39.5, aborting a prepared verify-only branch transaction
removed its lock. Killing the Git process with `SIGKILL` instead left the branch
lock on disk; a second verify-only transaction refused. Refs, index bytes and
working files were unchanged. This tests a killed lock holder during capture,
not recovery after a partially applied commit or a power loss. Production
remains disabled. Qualify interrupted acquisition, cleanup, and a competing
writer replacing a lock before considering automatic recovery. Production
must independently verify any eventual capture, refuse unsupported layouts
or policy and recheck the baseline before publication.

### Lock order and interrupted capture — WT-03

`python3 commit/qualification/test_capture_window.py -v` exercises actual
Git processes in newly generated worktrees. It never accepts a repository
path. These observations are from local Linux Git 2.39.5, with a files ref
backend, regular index and fixture-owned configuration. They are not a
macOS qualification, crash-recovery implementation, or permission to write.

**A stable index read is not enough.** With only a verify-only transaction
protecting HEAD and the named branch, a descriptor opened on the old index
still returned its complete original bytes after an ordinary `git add`
replaced the index. But when `git switch` tried to switch to a different tip
under those same ref locks, it failed on `HEAD.lock` *after* installing the
new branch's file in both the working tree and index. HEAD remained on the
old branch. Do not use the ref-only variant for capture. In the control,
taking the selected index lock **first**, and releasing it **last**, made the
same switch refuse on `index.lock` with the full before/after fixture state
unchanged. Staging in the sibling worktree remained possible. This automated
control starts the switch **after** acquisition.

A separate Linux Git 2.39.5 experiment reversed the order. The fixture started
a native `git switch` to a tip adding 512 files. The test paused its own Git
child after it had created the first new file and while Git still held the
index lock. The capture probe reported a busy index. The lock identity, Git
metadata bytes and checkout file contents matched across the refused attempt.
Git then resumed, switched to the expected branch and tip, preserved the
pre-existing staged and unstaged diffs and untracked file, and left no locks.
This was a one-off observation, not a timing-dependent CI test. It covers
contention while Git **still owns** `index.lock`, not the interval between
installing the new index and updating HEAD. A free lock alone is not evidence
that the whole switch has finished.

The 11 checks cover the index-first control, branch and same-tip HEAD
contention, sibling staging, prior busy locks, cancellation and three
separate failure boundaries:

| What stopped | What remained in the fixture |
|---|---|
| Only the writer to Git's command pipe died | Git saw EOF, aborted its explicit [verify transaction](https://git-scm.com/docs/git-update-ref), and released both ref locks. This case has no index marker. |
| The fixture owner died while holding the index and running Git | Git saw EOF and released its ref locks; the owner's index marker remained. Retry identified it and refused. |
| Git itself was killed while its verify transaction was prepared | A ref lock remained; retry refused and did not delete it. |

No capture attempt commits or repairs anything. The tests compare the
selected ref, raw index, staged/unstaged changes and working files. The live
fixture owner also leaves a deliberately replaced lock alone. The fixture
identity check followed by unlink is **not** a race-free stale-lock recovery
protocol. Nothing here licenses automatic cleanup in a real checkout.

**Registration is a separate blocker.** Ordinary `git worktree move` succeeded
while both the index and ref locks were held. The open index remained readable
after the move. The probe detected the changed registration, refused the
result, and preserved the user's move. End checks cannot detect a move away
and back. This limits what the locks prove. Under the initial usage rule
below, a concurrent move or switch of this target is unsupported. Verified
registration, refusal on observed changes, qualified policy, independently
complete objects, bounded lock duration and safe interruption handling are
still required.

### Finding: index and ref locks do not cover a whole branch switch

**Stop treating the index-first experiment as proof that the checkout has
settled.** Upstream source shows the order on the ordinary named-branch switch
path in both Git versions relevant here:

| Git source | Install the index and release its lock | Later, point HEAD at the target branch |
|---|---|---|
| 2.39.5 | [`merge_working_tree`](https://github.com/git/git/blob/cc7d11c16782041a6bb73e2fb56417b7d4c6d186/builtin/checkout.c#L871-L880) uses `COMMIT_LOCK` | [`switch_branches`](https://github.com/git/git/blob/cc7d11c16782041a6bb73e2fb56417b7d4c6d186/builtin/checkout.c#L1142-L1155) then calls `update_refs_for_switch` |
| 2.54.0 | [Index installation](https://github.com/git/git/blob/94f057755b7941b321fd11fec1b2e3ca5313a4e0/builtin/checkout.c#L928-L938) | [Subsequent ref update](https://github.com/git/git/blob/94f057755b7941b321fd11fec1b2e3ca5313a4e0/builtin/checkout.c#L1206-L1219) |

For a regular index, `COMMIT_LOCK` renames the lock file into place as the
index. There need not be an `index.lock` between those two steps. The new
index can therefore coexist with the old branch and parent. That combination
can also be legitimate: someone can stage those same file changes without
switching branches. Neither acquiring both locks at that point nor reading
the same values twice tells Pithos which situation it has observed. This is
a conclusion about the protocol from the tagged source, not a claim that a
host test caught that exact interval. The 2.54.0 source check is not a new
macOS run.

Calling native `git commit` instead of comparing state before and after is
not itself an exact-proposal contract. It builds from its selected index,
updates HEAD, then finishes index handling; see [2.39.5](https://github.com/git/git/blob/cc7d11c16782041a6bb73e2fb56417b7d4c6d186/builtin/commit.c#L1830-L1853)
and [2.54.0](https://github.com/git/git/blob/94f057755b7941b321fd11fec1b2e3ca5313a4e0/builtin/commit.c#L1938-L1960).
A prior Pithos check does not bind all those steps to the branch and tree
shown in the dialog. Conversely, building an immutable commit from the
approved tree and parent and advancing a named ref only if its tip matches
protects that ref update, not the checkout's registration or remaining staging.

Updating only the branch is not a general workaround. In a separate
partially staged fixture, private staging added the remaining hunk of
`plain.txt` to the proposal. Comparing the unchanged copy of the host index
against the proposed tree showed that hunk **staged in reverse**. No branch
was advanced for this comparison. Leaving index *bytes* alone does not
preserve staging as the user sees it relative to the new commit.

[ADR 0006](adr/0006-one-git-writer-per-linked-worktree.md) resolves the
product question: one Git writer per target during `/commit` is a documented
operator rule, not an enforced guarantee. No timing test, Pithos-only mutex
or check that an IDE is closed proves the rule was followed. Qualify capture
with the selected target settled and other worktrees independently writable;
continue testing safe refusal of observable conflicts. The rule does not
authorize trusting container-supplied paths or skipping final revalidation,
staging preservation, approval or recovery. Production remains disabled.

### Private object import under the one-writer rule

`commit/qualification/selected_staging.py` pins the generated target's branch,
parent and raw index under the short fixture locks, then releases the locks.
It lists objects from that parent and the **saved** index using Git's
`--single-worktree --indexed-objects`, imports the listed objects into an
empty private repository, checks the object set and runs private `git fsck`.
Before returning, it rechecks the target and refuses changed inputs. No
source ref is updated and no shared object directory is mounted or retained.

Three cases in `test_private_staging.py` passed on local Linux Git 2.39.5:

- A sibling stages its own new blob **between pin and import**. Its blob is
  absent from the private store. With the common repository then hidden,
  the private view still has the selected staged-only blob and packed parent
  history, matches the target's index bytes, diffs, entries/flags and tree,
  and can stage the remaining hunk. The four source checkouts match their
  snapshots apart from the sibling's intentional staging.
- If the target's index changes after pinning, import refuses and preserves
  that staging; it does not restore the old index.
- If a staged-only blob is unavailable, import refuses rather than returning
  an incomplete view. Both failures discard only private scratch.

These are small, controlled fixtures with regular SHA-1 indexes. The fixture
validators still inventory shared metadata. This is not a production path
opener, a bound on object-transfer resources, proof against every overlapping
writer, or a Docker mount test. Real host admission, supported repository
policy/layouts and plain/managed private-view qualification remain open.

**Standalone Docker check (verified on macOS Docker Desktop).** The opt-in
[host runner](../commit/qualification/private_docker.py) uses a cached local
Pithos base image with two read-only fixture binds: the target checkout and
its private metadata seed. A fixed guest copies that seed into container
tmpfs and runs Git there. The host checks both Git views against an independent
private control, including partial staging and the tree after adding just
`plain.txt`. It also checks that the original pointer's target is unavailable,
the sibling-only blob is absent, and the original repositories and seed have
not changed. See the [host instructions](../commit/README.md#private-staging-in-docker-qualification-only).
The macOS 26.6.2 arm64 run used Docker Desktop's Linux daemon 29.10.1.
Replayed the checks on `.pi/private-docker-q2ky3d8i.json` (SHA-256
`b47e3d4e0aca47b4e9b3ff57c9c964ffea7865a008941dc598df7c487b562d15`).
All seven source hashes matched the reviewed bundle. Configured and resolved
mounts both showed only the two expected read-only binds; the guest saw no
linked administrative directory and used writable tmpfs for private Git.

The guest matched the independent host control before and after staging.
Recomputing the trees from the recorded index entries yielded `0c4dedb23383`
then `e94e40543ae6`: only `plain.txt` changed in the private index. HEAD and
branch stayed fixed; the unrelated edit remained unstaged, `scratch.txt`
remained untracked, and the sibling-only blob was absent. All five recorded
before/after fingerprints matched (four source checkouts and the private seed);
the runner reported exact-ID container removal. This is report verification,
not a second host run. It does not qualify a native Linux host, either Pithos
launcher, admission of user worktrees, host approval, recovery, or publication.

### Read-only check: which worktree did the host select?

[`host_registration.py`](../commit/qualification/host_registration.py) takes two inputs from fixture setup: the selected checkout directory and the approved repository's common Git directory. It does not derive either from `.git`, `.pithos`, or `git rev-parse`. It opens both directories without following symlinks, then looks for **one** `worktrees/*/gitdir` record that names the selected checkout's `.git` file. Only then can that checkout's pointer match the identified admin directory. The `commondir` record there must be exactly `../..`. The pointer and reverse records are compared as data, never followed as paths. The check runs neither Git nor Docker, and creates no files or locks.

In the [disposable Git tests](../commit/qualification/test_host_registration.py) on Linux (Git 2.39.5), both worktrees started on the same commit. Giving `api-a` the pointer from `api-b` caused refusal. Paths, file types, modes, symlink targets and file contents matched before and after refusal across the fixture. That includes both indexes, refs, unrelated edits and the deliberately wrong pointer. A valid renamed checkout passed even though its admin directory kept the old name. The probe also refused a mismatched repository, two backlinks to the same checkout, missing or symlinked records, a redirected `commondir`, and either pinned root replaced at its original path. It rejected a forward record containing a line break in the admin name, even when the raw records otherwise agreed: Git can interpret trailing line breaks as a terminator.

This is a **standalone registration check**, not permission to mount the returned path. It tests standard absolute records on a local filesystem, with a 4 KiB record limit and at most 256 registration entries. It does not qualify filesystem aliases, detect every concurrent registration change, bind a later Docker mount to an open directory, or decide which common directory a real launcher may trust. Those checks, repository policy and bounded object transfer are still open. Neither launch mode nor production commit behavior changed.

### Launcher check: the checkout is selected, the external repository is not

Both launch modes start from the host process's working directory. In the plain path,
`src/main.rs::run_run` passes it as `RunRequest.workspace`;
`src/docker/run.rs::run_inner` requires its canonical path. In the managed
path, `src/main.rs::run_broker` passes it to `HostInputs::prepare`;
`src/docker/managed/probes.rs::start_pi_with_search_socket` captures and
rechecks that workspace. Both use `src/docker/workspace.rs::mount` to give
Docker a **source path string**, not an open directory. Neither supplies
an independently selected common Git directory. `PITHOS_REPO` selects
plain-run Pi configuration overrides, and the workspace broker grant lists
Docker actions, not authority to read an external repository for staging.

Rechecked the four `plain-api-{a,b}` and `managed-api-{a,b}` reports from
macOS baseline attempt 5. Each guest reported the expected cwd and mount
destination, not its sibling's, and the exact expected `.git` pointer. Its
external admin directory was unavailable. The four host before/after pairs
matched. These are existing observations, not a new Docker run: matching
paths in the guest do not prove which host directory Docker actually bound
if the source was replaced. The standalone private Docker check supplied
its own trusted roots; it did not fill this gap in either launcher.

**Decision:** [ADR 0007](adr/0007-remember-approved-primary-repositories.md)
chooses one-time host enrollment. Neither launch command gains a repository
argument. The following is qualification evidence, not a shipping command.

### Remembered repository approval in a disposable host registry

[`repository_approval.py`](../commit/qualification/repository_approval.py)
implements three operations for local fixtures. `remember` takes the primary
checkout selected by the host. It records that path and the device, inode and
birth times of the primary and its direct `.git` directory. Only the private
registry changes. `identify` takes the current checkout, **not** a primary
path. It reads the saved approvals, checks the pinned directories, and uses
the reverse registration check above before accepting a matching forward
pointer. Nothing in that pointer grants permission to open a host path.
`forget` removes the record by its original primary path, even if the primary
is gone. A new lookup always reads current approvals.

The fixture store is a pre-created, owner-only directory outside the checkouts.
Records are bounded, owner-only regular files. Updates use an exclusive,
nonblocking lock on the directory; lookup holds a shared lock only during
the check. Enrollment publishes a complete file by rename. If syncing the
directory fails, the writer retracts only its newly published record under
the lock. If that removal or its durability cannot be confirmed, it reports
an uncertain outcome, not a clean refusal. Revocation likewise reports a
failure to confirm durability. Other stored approvals are not overwritten. The probe checks at most 32 approved primaries
and 256 registrations per primary. If a stale or unreadable entry prevents a
complete check, lookup refuses rather than selecting the first match. Forget
the stale entry before retrying. These are probe limits, not CLI contracts.

In the [tests](../commit/qualification/test_repository_approval.py), one process
enrolled a primary and fresh processes identified each of two linked worktrees.
A worktree created after enrollment was recognized without refreshing the
grant, including after normal Git staging. Revocation still worked after
the primary moved. Replacing just the primary
or just its `.git` directory did not transfer approval. Conflicting backlinks
across two approved primaries, a same-tip sibling pointer and unsafe registry
state refused. Linux birth-time checks use the system `stat` on an open file
descriptor, not on a project-supplied path. Filesystems without usable birth
time are unsupported. These stamps detect observed replacements, not a forged
filesystem or restored snapshot. The Mac path has not been qualified.

**Before integration:** keep the real registry outside *all* writable binds,
not just the selected checkout. A separate writable mount of the primary or
its common metadata also makes its backlinks unsuitable as independent host
evidence; the probe assumes trusted, unexposed fixture metadata. Still prove
that the approved objects are the ones used for private capture and Docker
binding, and recheck revocation at use. Forgetting a repository cannot undo
a previous export. This change enrolls no real repository, gives no launcher
new access and does not change ordinary-clone behavior.

### Cross-session mount check: two worktrees fit, a writable primary does not

`api-a` and `api-b` can each have a writable checkout bind without exposing
`api/.git`. Starting Pi in `api` itself is different: its normal workspace
bind contains the same `.git` directory that supplies the independent
registration for both linked worktrees. A private approval file alone cannot
make that registration trustworthy.

| Launch mode | Host sources relevant to this check |
| --- | --- |
| Plain | `src/docker/run.rs` binds the workspace read-write. Present `PITHOS_REPO` settings, skills, prompts and themes are also writable binds. The generated extension list and clipboard shim are read-only. Check all sources, not just the working directory. |
| Managed | `src/docker/managed/probes.rs::mounts_match` expects the workspace bind read-write. The Pi home is a named volume; broker and optional Pi client files are separate read-only binds. The inspection is for the owned resource, not every session on the host. |

Three focused Rust checks passed locally: plain workspace mount arguments,
the managed coordinator's fake-Docker run (including the workspace write
mode), and plain CLI refusal to bind existing private host control state.
The static `src/web_search/config.rs::guard_mounts` checks known control
locations, not dynamically enrolled primary repositories. Mac attempt 5
independently corroborates ordinary host Git writes in both modes and the
absence of external admin metadata in four linked launches; it was **not**
a concurrent-session isolation test. No new Docker run was performed.

The [compatibility probe](../commit/qualification/mount_compatibility.py)
checks the same condition in either order: compare all outstanding and
proposed host bind sources with the private approval store, then with the
common `.git` of **every** enrolled primary and the proposed enrollment.
A source equal to, inside or above a protected directory conflicts. The
probe compares filesystem identities along each path, refuses unknown or
unsupported inputs, and does not treat read-only as permission to expose
private data. The [fixture cases](../commit/qualification/test_mount_compatibility.py)
cover two sibling worktrees, an unrelated ordinary checkout, an auxiliary
file bind, an enrollment requested after a conflicting bind, and a bind
proposed after enrollment. No check creates a mount, grant or reservation.

**Limit:** this is a compatibility result for stable local fixture paths and a
complete, host-supplied inventory. The test shows that two checks against the
same initially empty state can both pass separately even though the proposals
conflict together. The launchers would need one host decision point covering
enrollment and mount admission, including pending, detached and restartable
containers until positively settled. A list of running containers is not
that inventory. A previously writable primary does not regain trustworthy
registration merely because its container exits. Initial trust, filesystem
aliases, path replacement before Docker binds, and complete launcher coverage
remain unqualified. ADR 0006's one-writer rule is not a mount guard.

**Layout decision:** [ADR 0008](adr/0008-keep-the-existing-primary-checkout.md)
keeps `/src/api` as the original primary, with `/src/api/.git` in place. The
goal is concurrent use with `/src/api-a`, not alternating by forgetting and
re-enrolling the repository. The existing whole-primary writable bind does
not meet that goal safely. The compatibility check above remains a refusal
of that bind, not a refusal of every possible primary session.

### Keeping the original primary: what private staging solves

In the [Linux fixture](../commit/qualification/test_primary_view.py), the real
primary on `main` and its linked checkout on `feature-a` started at the same
commit with **different partially staged versions** of `plain.txt`. Each private
Git directory imported its own staged version and not the other's. Two workers
created and renamed a top-level file in their respective working directories.
Each saw the host replace its file with an editor-style atomic save, staged the
new contents privately, then deleted the working file. In both private indexes,
only that file was added. Both host indexes, refs, object stores and final
working contents matched their starting snapshots.

This is a **Git control**, not two Pi sessions. The workers used the real
fixture directories on purpose: normal path access could still reach the
primary's `.git`. A second control exposed only hard links to the original
working files. An in-place edit appeared on the host, but an atomic save left
the other side reading the old file; top-level creates and deletes weren't
shared either. This rules out a directory of links as the live view. A normal
[Docker bind](https://docs.docker.com/engine/storage/bind-mounts/) takes a
source path, not a filename exclusion policy.

**Separate commit constraint:** Git resolved `refs/heads/main` into the
private repository, not the host primary. Its reported Git directory and
common directory were identical, which satisfies today's local-repo check in
`commit/extension/src/commit.ts`. A successful local commit there would only
advance the private branch. It must not be reported as a host commit. No
commit, confirmation or hook was run for this check. Publishing to the host
would need a separately agreed primary workflow; do not copy private metadata
back or accept an in-Pi confirmation as host authority.

**Still to prove:** supply a host-controlled filesystem view that forwards
working-file operations but does not export the underlying primary or registry.
With a linked session open, repeat the two-way file operations through the
actual mount and verify the host metadata is inaccessible independently of Git
settings. Check all mount sources in both launch modes. This session had no
Docker CLI/socket or `/dev/fuse`, and the kernel refused an unprivileged mount
namespace. The earlier macOS result used a read-only linked bind and the then
reviewed versions of the fixture helpers, not this primary test. No new host
run or launcher support is claimed.

### Mac primary: test the file transport before building a Git filter

Both launchers currently pass the same path as Docker's bind source and as Pi's working directory (`src/docker/workspace.rs::mount`, `src/docker/run.rs::render_run_args`, `src/docker/managed/probes.rs::start_pi_with_search_socket`). An enrolled primary would need a different **source**: the host's working-files-only view. The **destination** must stay the original checkout path so that editor paths, session lookup and launch commands stay the same. The managed mount check would also need to verify the two paths separately. Neither launcher does this today.

Two Docker options do not supply that source:

- [`bind-recursive=disabled`](https://docs.docker.com/engine/storage/bind-mounts) excludes **mounts** below the source. The primary's `.git` is an ordinary directory, not a mount. Putting a private directory over `.git` inside Pi would still select the whole primary as a host bind.
- [Synchronized file shares](https://docs.docker.com/desktop/features/synchronized-file-sharing) copy files into a VM cache and sync changes back. Docker documents that newly ignored files remain in the cache. Adding `.git` to `.syncignore` is neither a live working-directory view nor a way to retract prior exposure.

**Candidate, not a dependency:** Apple's [FSKit passthrough sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system.md) forwards file operations to an existing directory. It uses a user-space app extension, not a kernel extension; the sample calls for macOS 26, Xcode 26 and enabling the extension in System Settings. It forwards the whole directory: **the sample does not protect `.git`**. The [Docker Desktop settings](https://docs.docker.com/desktop/settings-and-maintenance/settings) describe sharing host directories, but do not establish that the selected backend forwards edits through this kind of mount. Pithos currently packages a CLI binary, not a Mac app (`.github/workflows/release.yml`). Testing the sample would not adopt a new packaging or installation requirement.

**Approved scratch test; blocked at signing on the reported Mac.** The operator verified the runner checksum and cached Docker Desktop image on macOS 26.6.2 with Xcode 27.2. Xcode then refused to provision the sample's FSKit Module for the selected Personal Team. This is a prerequisite failure before the transport probe, not a result about whether Docker can serve the mounted files. The operator agreed to temporarily enable the user-space sample for this test only. Follow the [Mac runbook](../commit/qualification/fskit-mac.md) with a reviewed private copy. The [offline controls](../commit/qualification/test_fskit_transport.py) cover the exchange, both bind inventories, the extension-specific log check and refusal to guess about cleanup. They do not run the extension or Docker.

1. Use a reviewed host-private build and a new scratch directory containing only generated text files: no repository, `.git`, home bind or credentials. Mount the sample at a separate, initially empty path. Record the existing local Docker Desktop backend and versions. Do not change sharing settings to make the test pass.
2. Bind **only the mounted view**, not the backing directory, into a disposable container with no network or elevated privileges. Use a trusted cached image. Before Docker create, read a fresh backing-only marker through the mounted view. Inspect the configured and resolved bind before starting the peer. Have the peer read the same marker before allowing its first write. Neither read identifies the extension that handled the request. Require a host-side observation from the filesystem extension for a unique filename created by the guest. Identical bytes alone cannot distinguish the mounted view from direct access to its backing directory.
3. Keep both sides open. Have each side create, rename, atomically replace, then delete a top-level file; after each acknowledged operation, have the other side reopen the name and verify the exact bytes or absence. A stale read, missing edit, or inability to establish which source served the guest is not a pass.
4. Confirm the fixture container is gone before unmounting. If ownership or cleanup is uncertain, report it and stop; don't force-unmount or prune. Restore the extension's previous enabled state. A pass would establish **transport only** on that Mac. A failure would stop this route before we invest in a filter.

Only after a transport pass is it worth testing a host-controlled filter with a disposable primary and linked checkout: prove the real `.git` and registry are inaccessible across all binds, private staging stays independent, and loss of the view never falls back to the raw primary. Repeat in both launchers with both sessions open. Neither the sample nor an empty directory listing proves those properties. No extension was enabled and no Docker run was performed for this source review. Linux is a separate qualification.

### Mac primary: no separate install

[ADR 0010](adr/0010-no-separate-install-for-worktree-support.md) rules out a separate macFUSE install. The Apple sample above is historical qualification work, not the next operator step.

**Candidate for an early refusal test: the Mac's WebDAV client** (file access over HTTP). [Apple documents mounting WebDAV](https://support.apple.com/guide/mac-help/mchlp1546/mac); its [mount manual](https://developer.apple.com/library/mac/documentation/Darwin/Reference/ManPages/man8/mount_webdav.8.html) says a writable mount needs a server that supports locking. In this proposal Pithos would supply the server, not enable system File Sharing. The IDE would still edit the backing directory directly. Only the authenticated, session-specific, filtered view mounted by the Mac client would be a Docker bind source. Loopback alone is not authentication. Neither Apple nor Docker documentation establishes fresh reads after direct IDE edits, POSIX semantics for source trees, or forwarding of this volume through Docker Desktop.

**Source check: park the default WebDAV client before asking for a Mac run.** In Apple's published `webdavfs-403.0.0.0.1`, [`network_open`](https://github.com/apple-oss-distributions/webdavfs/blob/a239d37d7407700119e9c92f66f38ab0a296cb0f/mount.tproj/webdav_network.c#L3386-L3418) can skip asking the server on a read-only reopen after a completed download. [`NODE_FILE_INVALID`](https://github.com/apple-oss-distributions/webdavfs/blob/a239d37d7407700119e9c92f66f38ab0a296cb0f/mount.tproj/webdav_cache.h#L134-L155) gives that validation a 60-second lifetime. This is not a prediction that every save stays stale for a minute; it is a path on which even a perfect server cannot answer the reopen with fresh bytes because it gets no request. The [name lookup code](https://github.com/apple-oss-distributions/webdavfs/blob/a239d37d7407700119e9c92f66f38ab0a296cb0f/webdav_fs.kextproj/webdav_fs.kmodproj/webdav_vnops.c#L1047-L1084) also caches missing names. This source is not an attestation of the operator's installed build. A single lucky file exchange would not settle either behavior; revisit only with evidence of a supported way to revalidate ordinary client opens and lookups immediately after external writes.

If that condition changes, start **without Docker or Git**: expose only generated files; warm a file and directory listing through the mount, then replace the backing file with different bytes of the same length and change the directory entries. Immediately reopen and relist from the mount. Check writes in reverse against the backing files, including atomic rename. Stop on stale bytes, names or delayed writeback; no polling until it passes. A pass would justify a Docker transport test, not prove isolation. Later gates include executable modes, symlinks, protection on *every* operation, actual serving-process evidence and no raw bind on view loss. No host test or implementation was run.

**Alternative with a different cost:** Docker Desktop's [built-in local volume driver](https://docs.docker.com/reference/cli/docker/volume/create/) accepts NFS mounts. A Pithos-owned file server could supply a filtered volume directly to Docker instead of re-sharing a mounted Mac volume. The driver is not the filter; do not export the raw checkout using system NFS. This route needs proof that the Docker VM alone can access the right session's export, that cache and recovery behavior meet the live-edit contract, and that no Pi network or privilege guard changes. Defer it rather than opening a host service to make a demonstration work.

**NFS decision for this design: do not run a host probe with the stock local driver and `sec=sys`.** Docker mounts the export on behalf of containers; Pi need not gain mount privileges. But [Moby 29.10.1 `localVolume.Mount`](https://raw.githubusercontent.com/moby/moby/docker-v29.10.1/daemon/volume/local/local.go) mounts once, counts subsequent attachments and returns the same path. It does not use its `id` argument to authenticate a container to the server. [Docker documents](https://docs.docker.com/engine/storage/volumes/) simultaneous attachments and volumes surviving container exit. A second attachment admitted by the daemon need not produce a second NFS mount request. This does **not** mean an ordinary unprivileged sibling can attach arbitrary volumes.

There are two distinct checks. On the network, [Docker Desktop's host-facing network identity](https://docs.docker.com/desktop/features/networking/) is not a Pithos session. [`AUTH_SYS`](https://www.rfc-editor.org/rfc/rfc5531#section-14) carries client-supplied IDs, not proof of the approved peer. Neither filtering `.git` nor picking a different port authenticates requests for the remaining writable files. On the Docker side, even authenticating the NFS client would not control which containers get the already-mounted volume. A volume name or a one-time inspect is not lifetime admission. Both launchers currently request a workspace bind, and `src/docker/managed/probes.rs::mounts_match` checks one managed resource, not daemon-wide attachments.

Revisit only with a concrete design for **both** a session-scoped, authenticated transport with no broad host listener and trusted attachment control covering creation, reuse, restart and revocation. Keep credentials out of inspectable volume options; Moby also persists options. Keep server-side confinement to the selected working files and fail closed on view loss. A private VM address, Pi's egress policy, Kerberos client authentication alone or a successful file exchange would not settle both checks. No system NFS export, Docker settings change, network listener or experiment was needed for this finding. It rules out the stock recipe, not all authenticated file transports.

**Who controls attachments today?** Neither launcher currently creates a *workspace volume*. Both select a writable workspace **bind** and a separate named **home volume**. For a hypothetical filtered volume there are three different actors:

| Actor | What the code controls | Where its evidence ends |
| --- | --- | --- |
| Plain host launcher | `src/docker/run.rs::render_run_args` builds `docker run --rm` with the workspace as both bind source and destination. `finish_home_use` distinguishes client exit/detach from confirmed absence before clearing home-use state. | Auto-removal on exit does not stop a detached container. The marker concerns the home; it neither reserves the workspace source nor prevents a second attachment. |
| Managed host launcher | `start_pi_with_search_socket` in `src/docker/managed/probes.rs` records the intended resource before spawning the foreground run. `inspect_resource` requires restart policy `no`, no auto-remove and matching configured/resolved mounts. `cleanup_resource` rechecks the selected daemon and full container ID before removal, then checks absence. Broker app argv is fixed (`src/broker/app.rs::docker_run_argv`); the caller cannot supply a volume flag there. | These are checks on an owned container, not a Docker admission policy. No automatic restart is not the same as preventing a host Docker client from starting a retained stopped container. Cleanup of one ID says nothing about another container using the same volume. |
| Other clients of the same daemon | `src/docker/managed.rs::home_mounted` already asks for **all**, including stopped, consumers of a specific home volume. That is a useful pattern for detecting existing references. | A list cannot stop a later create/start. Neither launch path mediates commands an independently authorized host Docker client sends to the daemon. This is not a claim that Pi has those permissions. |

**Consequence:** a shared reservation could serialize *Pithos-controlled* creates and retain uncertainty across detach or crash; it cannot bind other Docker clients. Do not equate trusting the operator/daemon with assuming all Pithos sessions are serialized. Do not propose daemon-wide changes to close the gap. A useful next design check is whether a Pithos-shipped transport can avoid a reusable daemon volume entirely and stop serving when its session ends. It would still need to enforce the working-file boundary and qualify live edits. No such transport is established by this trace.

**Session-scoped candidate (source screen only): a Mac-local SMB view.** Pithos could ship a restricted SMB file server, use a fresh authenticated loopback session and mount its filtered view in a host-private directory. Docker would bind only that view at the original checkout path. The raw checkout, server credentials and mount parent must never be container bind sources. This needs neither a named Docker workspace volume nor enabling the Mac's system File Sharing server. Moving a FUSE mount into Pi instead is not a shortcut: [Docker's documented FUSE setup](https://docs.docker.com/engine/containers/run/) adds a device and `SYS_ADMIN`, contrary to the current managed launch checks.

Unlike the WebDAV source examined above, Apple's [SMB client manual](https://github.com/apple-oss-distributions/SMBClient/blob/99da2d9a4bbe17cde3cee382ad3edc16e25f5535/mount_smbfs/mount_smbfs.8#L65-L86) documents per-mount `nodatacache`, `nomdatacache` and `forcenewsession`. Its [kernel code](https://github.com/apple-oss-distributions/SMBClient/blob/99da2d9a4bbe17cde3cee382ad3edc16e25f5535/kernel/smbfs/smbfs_vfsops.c#L1333-L1351) also disables directory enumeration caching with `nomdatacache`; [address handling](https://github.com/apple-oss-distributions/SMBClient/blob/99da2d9a4bbe17cde3cee382ad3edc16e25f5535/lib/smb/nb_net.c#L163-L178) allows a nonstandard loopback port. No global SMB tuning is proposed. These are source observations, not proof of freshness or interoperability on the operator's Mac. [Name lookup has a separate cache path](https://github.com/apple-oss-distributions/SMBClient/blob/99da2d9a4bbe17cde3cee382ad3edc16e25f5535/kernel/smbfs/smbfs_vnops.c#L11306-L11349).

**Security gate before a Mac test:** a fresh SMB session identifies the Mac mount client, **not** a particular Docker consumer. If another container is given a bind of the same mounted path (or its parent), it uses the existing SMB session; it does not need to authenticate again. Replacing a named volume with a named host path therefore does not, by itself, solve the attachment question. Inventory and serialize Pithos-controlled bind admission. State explicitly which host Docker clients are trusted; do not claim exclusivity against independently authorized clients. Require a host-owned lifetime tied to the actual Pi container (not terminal detach), cancellation of existing server connections and pending writes, no reconnect using old credentials, and an empty non-backing mount point if the view disappears. Revocation cannot retract bytes already read. No general SMB share of the primary, credentials in argv, machine-wide config edit, or fallback bind is acceptable.

Only if that boundary can be met does a host-only scratch exchange make sense: warm an existing and a missing name, perform a same-size atomic replacement and a create/rename/delete on the backing side, reopen immediately, then repeat in reverse. Independently check rejection and lack of backing writes after server shutdown. Docker transport, both concurrent sessions, executable bits, symlinks, protected aliases and private Git remain separate gates. There is no selected server implementation, Mac run or product dependency.

**Cooperating-launcher control (no mounts).** The existing [broker daemon boundary](docker-broker-daemon-tdd.md#securityacceptance-boundaries) excludes hostile same-UID/root actors and malicious trusted daemons. That was precedent; [ADR 0011](adr/0011-trust-independent-host-docker-clients.md) now records the separate worktree decision. Regardless of host administrator trust, Pithos must not give one of its own sessions the other session's private view. In `commit/qualification/test_view_reservation.py` two fresh processes, representing plain and managed launch requests, contend for one generated directory. With unconditional inserts both succeeded. With comparison of existing and proposed sources and insertion in one SQLite write transaction, only one succeeds. The record survives both process exits; a fresh call refuses the claimed view but can claim a disjoint sibling. An auxiliary source exposing the private view conflicts in either admission order; refusal leaves no partial reservation.

**Release control (local process only).** A short-lived request process records a fresh claim and exits. A separate supervisor starts one non-forking child in the reserved directory and retains the exact child handle under that claim. Another claim cannot reuse the view while launch is pending, or claim its auxiliary directory while the child lives. With no trusted handle, release is refused even after the child has actually exited. After observing the exact child's termination, the supervisor can remove only that claim's rows in one transaction. A replacement can then claim both sources; replaying the old release cannot free the replacement. No timeout or PID lookup establishes ownership.

This model assumes a single trusted ledger, never-reused claim IDs, stable paths, one non-restartable consumer per claim and complete source lists from cooperating callers. Losing the supervisor's handle can block the view indefinitely. The experiment is not Docker recovery: an exited container can still exist and be restarted, and a stopped launcher is not a stopped file server. Before a launcher could release a real view it would need trusted evidence of no pending launch, removal of the exact consumer on the selected daemon, and shutdown of the session's serving connection and pending writes. Uncertain settlement retains the claim. No SMB or Git authority follows from the model.

**Restartable-consumer control (simulated Docker, real local writer).** Extending the child-only rule unchanged released a claim when the simulated container had merely exited, and after a failed writer exit. The separate container model now requires a closed launch and exact removal for the same claim, daemon and container, plus successful termination of the supervisor's single non-forking writer. Pending, unknown or mismatched observations leave the claim in place. In a separate control the writer acknowledged one pending scratch write, waited for EOF, wrote the bytes, and exited. Even with simulated removal, another claimant was blocked until the writer finished. The test read the saved bytes independently. No listener or repository was exposed.

The fixture **supplies** the terminal Docker observations; it does not obtain or authenticate them. Successful exit is meaningful only for this known writer, not a drain receipt for a general server. To bridge this result to a launcher, exercise the actual host observer against a controllable daemon adapter (including lost replies and selection changes), then separately qualify the real serving process and Docker Desktop. Never feed claimed terminal flags from Pi into host release.

**Managed Pi removal observer (real coordinator, fake Docker CLI).** `tests/managed_pi.rs::managed_pi_requires_confirmed_removal_on_the_original_daemon` exercises `ManagedDocker::reconcile_resources` after the foreground client has been reaped. In one case the fake removes the exact Pi container but returns a command failure instead of confirming the removal. In the other it confirms removal and returns an empty full-ID listing, but the following `info` identifies a different daemon. In both, the fixture's container record is actually gone; the coordinator nevertheless keeps `removed=false`, the request indeterminate and the credential file in place. The call log shows one removal of the recorded full ID. The ordinary cleanup controls still settle when removal *is* confirmed. This is existing managed-launcher behavior exercised under two new fault timings, not production release of a workspace view. The plain launcher, an actual Docker Desktop daemon and actual file-server drain were not exercised here.

**Plain launcher after detach (real launcher, fake Docker CLI).** `tests/web_search_cli.rs::plain_detach_name_observations_do_not_distinguish_rename_from_removal` drives the search-enabled wait loop twice. The fixture records one full container ID at launch. After its first matching name query it either removes that record or retains the same ID under a different name. The launcher gets identical name-filtered replies (full ID, then empty) and returns successfully in both cases. The test independently checks the fixture inventory. `src/docker/run.rs::home_completion::Selection::verify` checks the final launch name and fingerprints client selection before and after the query, but does not remember the observed container ID or verify daemon identity. An empty name query is therefore not sufficient evidence for releasing a future workspace view, even on an unchanged daemon. This characterizes the existing home/search workflow, not a change to it. A workspace-specific observer would need host-owned launch intent, the original daemon and full consumer ID retained independently of its name, and a pending/unknown result if that binding was never established. Server drain and other attachments remain separate checks.

**Exact-ID alternative (offline, not a launcher change).** Docker CLI 29.10.1 [`createContainer`](https://github.com/docker/cli/blob/v29.10.1/cli/command/container/create.go) creates the cidfile before sending the create request and writes the daemon's returned ID afterward. [`runContainer`](https://github.com/docker/cli/blob/v29.10.1/cli/command/container/run.go) then attaches and starts by ID; interactive detach can return success without removal. Missing or partial cidfile contents cannot resolve a lost create reply. A candidate would require a fresh host-private location outside *all* mounts, no reuse of prior receipts, and independent binding of launch, daemon and ID. This is not a change to ordinary launches.

`observe_closed` in `commit/qualification/test_view_reservation.py` checks the narrower read-only observation after a single launch is known closed. With fixture-supplied receipt bytes and a recording query adapter, it checks the exact full ID (including stopped containers) between two original-daemon identity queries. A matching ID remains outstanding regardless of its name. Only a complete empty result on the same daemon yields the fixture removal observation. Changed daemon, mismatched receipt, malformed listing or a lost query reply yields no observation. This does not establish trusted receipt capture or recovery from a pending launch, actual Desktop transport, uniqueness of the bind consumer, or server shutdown.

**Accepted product boundary:** [ADR 0011](adr/0011-trust-independent-host-docker-clients.md) trusts independent host Docker clients not to bypass Pithos. Plain and managed Pithos launches still need serialized admission against complete inventory and must retain uncertain claims. This is not a mount qualification or a host-write grant.

**SMB server screen (Linux loopback only).** The [pinned Go server](https://github.com/go-filesystems/smb/tree/ce72e961596683991f54f9c452d5b569e56441bd) allows a custom storage driver and a caller-owned listener. `commit/qualification/smbscratch` tested its own client against its server, using an encrypted share, a fresh password and just three generated filenames. A client reopen saw a same-length backing replacement; listing and opening saw a backing rename even after a missing-name lookup. A client create/delete reached the backing directory. No Mac filesystem client, mount, Docker or real Git data was involved. The driver has no general path mapper and does not model file IDs or times faithfully enough for a Mac cache test.

Closing this server is **not** a write barrier. In a separate test, the driver paused one accepted write, the server closed its sockets and returned, and the backing bytes changed only *after* that return. A supervisor must close admission to backing operations and wait for accepted work to finish, or retain the claim. Socket closure alone is insufficient. The [upstream Mac test](https://github.com/go-filesystems/smb/blob/ce72e961596683991f54f9c452d5b569e56441bd/macmount_test.go) puts the password in argv and uses an in-memory share; do not run it as our host probe.

**Stopped versus removed (Mac report checked).** In the operator's `pithos-lifetime-run.jt107vcw/report.json`, the runner hash matched the reviewed `container_lifetime.py`. Both full-ID listings after exit still contained the same ID; only the listing after removal was empty. All three inspections showed no mounts. No name-based recovery, file-server shutdown or Pithos launcher ran in this test.

**Pending writes (Linux scratch).** With `Server.Close()` alone the drain assertion failed while an accepted write was held inside the backend. `smbscratch/drain_test.go` closes admission to its five synchronous mutation methods under a mutex and signals drain after the last callback returns. Queued mutations were refused and the accepted bytes were independently read after drain. Optional writable handles are not exposed. Callback completion is not proof of write success after errors, crash recovery, disk durability, or a full server shutdown.

**Executable bits affect backend choice.** A script at `0755` and a text file at `0644` must not both acquire the same mode in Pi. The [first server's attribute mapping](https://github.com/go-filesystems/smb/blob/ce72e961596683991f54f9c452d5b569e56441bd/attrs.go) distinguishes type and write protection, not the execute bit. Apple's [SMB client](https://github.com/apple-oss-distributions/SMBClient/blob/99da2d9a4bbe17cde3cee382ad3edc16e25f5535/kernel/netsmb/smb_smb_2.c#L7631-L7655) has a specific per-entry Unix mode field in its extended directory response. No qualified mapping for this client has been found in the first server. In a separate [Mac-oriented server](https://github.com/macos-fuse-t/go-smb2/blob/277a9300411249a881a05f7a910f5a83ae3395f2/server/file_tree.go), `applemode/mode_test.go` verified that the Apple directory encoder actually emitted `0100644` vs `0100755` at bytes 94–95. No mount, end-to-end permissions or authentication tested. The [upstream terms](https://github.com/macos-fuse-t/go-smb2/blob/277a9300411249a881a05f7a910f5a83ae3395f2/README.md) offer AGPL or proprietary commercial licensing. No license route accepted, purchase proposed, or code linked into Pithos. Do not start the example passthrough server.

### One review and normal hooks in the enrolled primary: private candidate only

The operator approved **testing** one host review instead of the in-Pi prompt
for the enrolled primary, not changing the ordinary-clone contract. The
[fixture experiment](../commit/qualification/test_primary_hook_review.py)
uses a real temporary enrollment and two separate private Git directories.
The primary's partial hunk differs from every sibling's staged copy of the
same file. The test builds the proposal from one copy of the primary index.
The other copy has its own working files and runs normal Git. The primary
and private copy receive the same four fixed hook scripts from test literals;
the probe compares their contents and modes and runs them only in the private
copy. It never imports hooks or config from a user's checkout. For this test both indexes start with
the same staged contents; importing later changes from Pi for review remains
open. The single review callback is **simulated**, not proof of human consent.

| Observation on Linux, Git 2.39.5 | Result |
| --- | --- |
| One affirmative answer; hooks accept | The review named the host fixture checkout. The private ref and commit matched the displayed branch, single parent, tree, file list and full message. `pre-commit`, `prepare-commit-msg`, `commit-msg` and `post-commit` each ran once in order. Only the private branch advanced. |
| Decline, close, timeout or malformed answer | No private commit or hook invocation. |
| Either `pre-commit` or `commit-msg` vetoes | Git refused the private commit; no `post-commit`. |
| `pre-commit` stages the remaining hunk of the **same file**, or `commit-msg` rewrites the message | The private commit succeeded, but did not match the reviewed proposal. The file list alone would have missed both changes. No retry or second prompt. |
| The grant is revoked, the source index or hook changes, or the private branch switches to another name at the same tip during review | Stopped before running hooks. The operator's independent edit was not undone. |
| An unstaged file changes while the proposal is on screen | Branch and index still matched. Comparing the generated working files stopped the attempt. In a separate control, the pre-commit hook read the changed file in the private copy and vetoed. |
| `post-commit` stages an unrelated file and exits nonzero | The commit still matched, but the private index no longer did. Copying that index back would stage an unapproved edit. |

**Policy blocker:** in both rewrite cases the fixture `post-commit` hook
recorded the new private commit ID *before* the mismatch was detected. The
host branch never contained that commit. This matches
[Git's hook semantics](https://git-scm.com/docs/githooks): `post-commit`
follows a local commit; it is not a veto. Checking a private commit after Git
returns cannot guarantee that a notification refers to a successful host commit.

The fixture checks the source primary, linked checkouts and ordinary clone;
deliberate source edits during review are tested separately from preservation
when no one edits the source. These point-in-time comparisons do not freeze
live working files or cover arbitrary hook inputs. The fixture does not show
that arbitrary policy runs safely or faithfully, that
a guest's hook report is trustworthy, or that a native dialog is bound to this
operation. No host publication was attempted. Before accepting this design,
qualify how a post-commit hook can observe a confirmed host result, including
what happens on refusal, interruption or a lost reply. Do not silently skip or
replay hooks or use the private index to settle the host index.

### Deferred post-commit: what survives a lost reply

**An exact host commit and a durable local record are not enough to guarantee
one external notification.** The [process-loss experiment](../commit/qualification/test_post_commit_delivery.py)
starts *after* a synthetic primary has been seeded with a known child commit,
the matching index, and a remaining unstaged hunk. It assumes the upstream
publisher can confirm settlement; it does not implement that publisher.

A fresh worker checks the simulated settlement result and the primary's path,
named branch, tip and raw index fingerprint. It checks the private branch,
tip and staged entries/flags too. Missing or refused confirmation, an old
ref with the new index, a matching ref with a different index, and a same-tip
branch switch all withheld the hook. Even when both indexes agreed with each
other, adding the same unapproved hunk to both still withheld it. These are
point-in-time reads on a settled fixture, not an atomic publication check or
a way to infer consent.

For one known attempt the worker records `started` in SQLite, then invokes
Git's `post-commit` hook in the private copy. The fixed hook appends its HEAD
to a separate receiver log. After Git exits successfully the worker records
`returned` before replying. Each recovery call runs in a new process. It can
read the journal but does not consult the receiver. The test observer counts
the actual appends separately. These are separate roles under one test account,
not a sandbox for running repository code.

| Interruption point | Journal on restart | Receiver appends | Result without a retry |
| --- | --- | ---: | --- |
| After the claim, before launching the hook | `started` | 0 | Unknown; the notification was missed. |
| Hook killed just before its append | `started` | 0 | Unknown. |
| Hook killed just after its append and file sync | `started` | 1 | The same unknown result. |
| Git returned success; worker died before recording it | `started` | 1 | Still unknown. |
| Worker recorded success, then died before replying | `returned` | 1 | Return the recorded outcome; do not run the hook again, even if the host index has since changed. |

In the two hook-kill cases, the caller got no reply and recovery saw the same
Git state and journal row. Deliberately replaying the hook in each disposable
trial produced **one** append in the first case and **two** in the second.
Not replaying avoids duplicates but can leave zero notifications. Recording
that a hook returned certifies its exit, not the success of arbitrary work it
might have started elsewhere.

**Accepted for the enrolled primary ([ADR 0009](adr/0009-report-uncertain-post-commit-outcomes.md)):**
once the exact commit and expected host index are confirmed, report the commit
as confirmed. If hook completion is unknown, warn the operator and do not run
the hook again automatically. Requiring exactly one external
effect despite process loss would need cooperation from the receiver (for
example, an attempt ID it can deduplicate atomically with its effect). Ordinary
Git hooks make no such promise. This experiment did not test a cooperating
receiver, power loss, production journal identity, a trusted dialog, Docker
isolation, or how to defer normal hooks without changing other policy.
No host writer or launcher behavior was added.

### Private preparation with a deferred post-commit hook

The [joined fixture](../commit/qualification/test_deferred_primary_hooks.py)
tests the gap between the two experiments above: can Git run its normal veto
hooks while preparing a private commit **without** firing the notification?
The synthetic primary already contains a known child commit. Only in the
private copy, the test moves the branch back to its parent, keeps the partially
staged file, then recreates the child with the seed's identity, dates and
message. This gives an independent commit ID to compare against without
implementing a host publisher.

For this one private `git commit` command, the fixture points `core.hooksPath`
at a fresh directory with only the fixed `pre-commit`, `prepare-commit-msg`
and `commit-msg` scripts. The original, complete hook directories stay in
place. The checks compare the source and private hook files against known
contents and modes. The worker checks them again before a new delivery claim.
No code from a user's checkout runs on the host.

- Both veto hooks could reject the private commit. A message rewrite or a new
  hunk in the same file produced a different commit ID. None notified.
- When the private commit matched the seed exactly, the receiver still saw
  nothing until the **simulated** upstream confirmation and the target checks
  passed. It then saw one notification; a duplicate request did not rerun
  either the validators or the notification.
- A lost hook receipt left the confirmed fixture branch and index untouched;
  recovery returned `hook outcome unknown` without a second notification.
  This exercises the recovery rule in [ADR 0009](adr/0009-report-uncertain-post-commit-outcomes.md),
  not a production reporting or publication path.
- An additional `reference-transaction` hook, an existing local `core.hooksPath`
  override, or a changed validator caused refusal rather than silently dropping
  policy. Removing `post-commit` after
  preparation also withheld delivery. If it was absent in both checkouts
  from the start, there was no notification hook to install or dispatch.

**Limit:** this is one known hook layout on Linux with Git 2.39.5. Refusing a
custom hook path is not supporting it. The fixture also refuses local include
and `hook.*` keys. [Git 2.54](https://git-scm.com/docs/git-hook/2.54.0), the
version seen in the Mac baseline, can run config-defined hooks in addition to
hook files. This is a documentation check, not a 2.54 runtime result. Neither
those hooks, hooks that locate helpers relative to their script, nor arbitrary
side effects are qualified.
A hook-file comparison is not a sandbox or proof of policy integrity while
code runs. This fixture starts with a settled primary and simulates its
confirmation; it does not bind a live Pi request or dialog, write a host
branch, or qualify either launcher's filesystem isolation.

## What the local commit client and launchers do today

Pithos's `create_commit` captures the symbolic HEAD and its resolved hash, then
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

In both launch paths, Pithos asks for local confirmation inside Pi. The
successful local callback is not evidence that a host-owned operation was
approved for a particular tree, message and branch. Passing that callback's
result to a host endpoint would not establish the required permission
boundary. The Docker broker grant is not a substitute for this proof.

### WT-04 host confirmation direction (accepted UI scope)

Read-only architecture review and inspection of the launchers confirm both
attach Docker directly to the user's foreground terminal. The managed
`InteractiveChild` contract explicitly excludes terminal handoff or another
terminal owner; its polling loop must remain responsive. Printing another
prompt or reading the same terminal would not establish independent consent.

[ADR 0004](adr/0004-host-dialog-for-linked-commit-approval.md) accepts a
separate host-native graphical review surface for initial linked commits.
It must show the verified worktree, full branch, parent, tree,
complete staged file list and complete message, replace the in-Pi linked
confirmation, and keep the decision on the host. This avoids changes to
Docker terminal ownership. A logged-in supported desktop session is required;
initial headless/SSH-only linked commits must refuse. Ordinary clones keep
their TUI confirmation. The UI scope is accepted, but a specific toolkit and
its trusted display/input, complete text, cancellation, helper availability,
isolation from Pi and lifecycle must still be proved.

Supporting a host-owned confirmation in the same terminal instead requires
substantial terminal mediation and qualification (including resize, signals,
detach and restoration). A separate trusted host review command in another
terminal would add a user workflow action. The user deferred headless review
to WT-SSH (`TSK-5cf746b3`), after qualified initial delivery. The proposed
separate-terminal command is not an accepted CLI contract. A Pi-automated
browser or container-reported yes is not independent consent. Plan-mode
protection must also remain in the client; it is not yet independently
attestable by the host.

### Native Mac dialog probe — WT-04

`commit/qualification/host_review.py` builds and runs an inert AppKit helper
from `host_review_macos.swift` on the Mac host. It uses fixed synthetic
worktree/ref/parent/tree/message/file-list values, not real repository data.
The helper accepts only review text on its private stdin, displays it in a
read-only scrollable window, and reports its local UI outcome. It neither
opens a Git repository nor receives a container request. The helper is built
in a fresh host-home temporary directory, outside the project mount, using
the host Swift compiler and an exact captured copy of the reviewed source.
The runner captures raw output even on failure, interruption or timeout,
then exports diagnostic JSON into `.pi/host-dialog-evidence-*.json` after
the helper exits. This exported file is not an approval channel or permission
token.

Run a reviewed host-owned copy of both source files from a trusted Mac
terminal. Its directory must be outside every active Pi mount. Do not execute
or compile the live writable workspace copy on the host alongside Pi.
For a coexistence check, leave a separate disposable managed Pi workspace
open in another terminal. From the Pithos checkout on the host:

```sh
probe_dir=$(mktemp -d "$HOME/pithos-dialog-probe.XXXXXX")
cp commit/qualification/host_review.py commit/qualification/host_review_macos.swift "$probe_dir/"
# Inspect the private copies and check their reviewed source hashes before running.
python3 "$probe_dir/host_review.py" --context managed --evidence-dir "$PWD/.pi"
```

The runner refuses a source copy inside the export checkout and asks the
operator to confirm the copy is trusted and outside all active mounts. It
cannot independently inventory those mounts. It records source/helper hashes
and the operator's confirmation. Use `--context plain` alongside a separate
plain disposable Pi launch, or omit the context flag for a standalone GUI
check. Context is the operator's declaration, not an automated association
with the launcher. No Pithos rebuild or provider login is needed.
The runner prints the action for five windows: inspect a long file list and
message, explicitly approve the first synthetic proposal, decline a changed
branch, close a changed-tree window, press Escape for a changed message,
and let the final window time out eight seconds after the helper starts.
The approval button is not the default.
Confirm that the expected fields (including the final staged file and message
lines) can be read and that the dialog disappears; the final operator
attestation also covers uninterrupted use of the existing Pi terminal. Use
repeatable `--case` options to rerun only individual incomplete cases.

Seven offline tests pass for complete display rendering, evidence identity
changes in every field, exact presenter event matching, nonaffirmative and
malformed outcomes (including duplicate JSON fields), refusal of ambiguous
or absent timeout evidence, preservation of raw diagnostics after interrupted
or invalid-UTF-8 output, and private-source/export path separation. These
address the concrete findings of the read-only review. The first review run
failed without a usable report; the follow-up review was completed.
A separate local inert subprocess test emitted a ready event then waited;
the actual runner timed it out, retained its raw output and reaped the
process without an approval. This is not a native-window test.
The runner refuses the current Linux container. The native helper uses
AppKit's documented [modal window loop](https://developer.apple.com/documentation/appkit/nsapplication/runmodal(for:).md)
and [default button property](https://developer.apple.com/documentation/appkit/nswindow/defaultbuttoncell.md).
No Swift compiler, macOS SDK or graphical host is available in this container.
The user completed the actual Mac run and exported
`.pi/host-dialog-evidence-yz_ci8xr.json` (SHA-256
`214116b1d05e8681f200d6bef0620377355bf3d9e27adee90fb9ed472fc8e223`).
Independently rechecked the recorded Swift/Python source digests against the
current files, all five distinct exact proposals and digests, raw UTF-8
presenter events, exit outcomes and both operator confirmations. All passed
on macOS 26.6.2 arm64: explicit approval, decline, red-window close, Escape
(decline), and timeout with no outcome. Full long list/message and actual
window observations are human-attested. The run was standalone; it does not
establish association with either Docker launcher. No Git operations were
performed or host writer exposed. Linux GUI toolkit and qualification remain
open. Successful manual GUI viability does not prove the actual linked
`/commit`/host request association, Plan authority, cancellation lifecycle or
one-confirmation contract. WT-04 remains unfinished.

## Next proof and stop condition

Under ADR 0002, Pithos now bundles the `/commit` command, `create_commit`
tool and their existing local workflow in source. The candidate to evaluate is one
host-owned interactive confirmation for linked worktrees, instead of asking
first inside the container. Ordinary clones retain their current local
confirmation. The host interaction must be independent of untrusted
container output and input. The ownership and initial native-dialog UI scope
are accepted; the transport, specific UI implementation and independent
consent are not yet proved. The one-time migration from Guild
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
