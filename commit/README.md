# Confirmed commit workflow migration (unreleased)

[ADR 0002](../docs/adr/0002-pithos-owned-commit-workflow.md) moves the confirmed commit workflow into Pithos. [ADR 0003](../docs/adr/0003-coordinated-commit-workflow-cutover.md) accepts a one-time breaking cutover instead of supporting legacy owners.

The Pithos source and image integration are implemented. The current installed launcher and Guild have not been replaced; the companion removal and actual host launch checks still need to happen before release. Linked-worktree commits are not enabled.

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

## Companion handoff

The unreleased companion-source change was prepared as a temporary local patch, `commit/migration/pithos-kit-guild-0.16.0.patch`, which is not tracked in this repository. Its base is [`pithos-kit.guild-v0.16.0`](https://github.com/anton-kochev/pithos-kit/tree/f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f), commit `f76f0cc06d6990ce28bb1777e9b9591ca7da3f1f` in the `pithos-kit` repository.

The patch removes the confirmed commit resources from Guild, updates its tests and user guidance, and regenerates the Atlas catalog. Guild's delegation, TDD and Plan restrictions remain in place. It does not change package versions or dependency locks. Forward application to a clean archive of the pinned source reproduced all 18 changed paths, including the deletions. Its SHA-256 is `e4b28ce64779d3bfae77d69aded384e4d8c4eeb321499a875c1fa0bed7110919`.

Obtain the local patch from the handoff author if it is not available. Apply this change in the actual `pithos-kit` source repository, not to installed npm packages. Use the pinned revision as the base, or review the patch against the newer source first. Check with `git apply --check` before applying. Rerun the affected package tests, typechecks, catalog generation and packing checks. Delete the temporary local patch once the changes are retained in the companion repository.

## Coordinated cutover

1. Qualify a Pithos build with migrated Guild or with Guild absent, in both plain and managed sessions.
2. Stop old sessions. Upgrade together and change affected `.pithos` package pins explicitly. Remove or disable any older Guild or Atlas resources that still own `/commit`, `create_commit` or the Conventional Commit skill. Restart with a rebuilt project image.
3. Check that there is one confirmed commit workflow. Older Pithos with migrated Guild lacks the workflow; newer Pithos with legacy owners is unsupported. Do not launch a mixed pair during the update.

No automatic legacy-owner selection, extra loader patch or compatibility shim is needed. Do not publish either half of the migration in isolation. The development checkout's old Guild pin stays in place until the companion update is available.

See the [feasibility evidence](../docs/linked-worktree-commit-feasibility.md) for verification results and outstanding real-host checks.
