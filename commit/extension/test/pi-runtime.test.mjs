import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

assert.ok(process.env.PITHOS_TEST_PI_PACKAGE, "Set PITHOS_TEST_PI_PACKAGE to the Pi installation to test");
const pkg = resolve(process.env.PITHOS_TEST_PI_PACKAGE);
const version = JSON.parse(readFileSync(join(pkg, "package.json"), "utf8")).version;
const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const extension = join(root, "src/commit.ts");
const skill = join(root, "skills/conventional-commit/SKILL.md");
const observer = join(root, "test/fixtures/runtime-observer.ts");

const runtimes = [["Node", process.execPath, join(pkg, "dist/cli.js")]];
if (process.env.PITHOS_TEST_BUN) {
    runtimes.push(["Bun", process.env.PITHOS_TEST_BUN, join(pkg, "dist/bundle/cli.js")]);
}

function launch(t, executable, cli, prompt, { args = [], planState, loadExtension = true, loadSkill = true } = {}) {
    const scratch = mkdtempSync(join(tmpdir(), "pithos-commit-pi-"));
    t.after(() => rmSync(scratch, { recursive: true, force: true }));
    const home = join(scratch, "home");
    const agent = join(scratch, "agent");
    const cwd = join(scratch, "worktree");
    for (const directory of [home, agent, cwd]) mkdirSync(directory);
    const report = join(scratch, "report.jsonl");
    let sessionArgs = ["--no-session"];
    if (planState !== undefined) {
        const sessionFile = join(scratch, "fixture.jsonl");
        const timestamp = new Date().toISOString();
        const entries = [
            { type: "session", version: 3, id: randomUUID(), timestamp, cwd },
            { type: "custom", id: "12345678", parentId: null, timestamp, customType: "plan-theme-state", data: planState },
        ];
        writeFileSync(sessionFile, entries.map((entry) => JSON.stringify(entry)).join("\n") + "\n");
        sessionArgs = ["--session", sessionFile];
    }
    // Qualify the selected module independently of the launcher's defaults.
    const result = spawnSync(executable, [cli,
        "--offline", ...sessionArgs, "--no-extensions", "--no-skills", "--no-themes",
        "--no-prompt-templates", "--no-context-files",
        ...(loadExtension ? ["--extension", extension] : []),
        "--extension", observer,
        ...(loadSkill ? ["--skill", skill] : []),
        ...args, "-p", prompt,
    ], {
        cwd,
        env: {
            PATH: process.env.PATH,
            HOME: home,
            TMPDIR: scratch,
            PI_CODING_AGENT_DIR: agent,
            PI_OFFLINE: "1",
            PI_SKIP_VERSION_CHECK: "1",
            PITHOS_COMMIT_TEST_REPORT: report,
            PITHOS_COMMIT_TEST_CAPTURE_FALLTHROUGH: !loadExtension || !loadSkill ? "1" : "0",
            TERM: "dumb",
            NO_COLOR: "1",
        },
        encoding: "utf8", timeout: 30_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    assert.doesNotMatch(result.stderr, /(?:failed to load extension|duplicate tool|extension.*error)/i);
    return {
        output: result.stdout + result.stderr,
        entries: readFileSync(report, "utf8").trim().split("\n").map((line) => JSON.parse(line)),
    };
}

// Run the actual shared launcher with only image/runtime paths redirected to a
// disposable tree. The workflow must be found by Pi, not by extra CLI flags.
function launchNative(t, runtimeName, prompt, { args = [], settings = () => ({}), explicit = false } = {}) {
    const scratch = mkdtempSync(join(tmpdir(), "pithos-commit-native-"));
    t.after(() => rmSync(scratch, { recursive: true, force: true }));
    const home = join(scratch, "home");
    const agent = join(home, ".pi/agent");
    const cwd = join(scratch, "worktree");
    const bundle = join(scratch, "image/commit");
    const runtime = join(scratch, "image/runtime");
    const bin = join(scratch, "bin");
    for (const directory of [agent, cwd, bundle, runtime, bin]) mkdirSync(directory, { recursive: true });
    for (const file of ["index.ts", "src/commit.ts", "src/plan-state.ts", "skills/conventional-commit/SKILL.md", "LICENSE", "NOTICE.md"]) {
        const source = join(root, file);
        mkdirSync(dirname(join(bundle, file)), { recursive: true });
        copyFileSync(source, join(bundle, file));
    }
    const extensionLink = join(agent, "extensions/pithos-commit/index.ts");
    const skillLink = join(home, ".agents/skills/conventional-commit/SKILL.md");
    writeFileSync(join(agent, "settings.json"), JSON.stringify(settings({ extensionLink, skillLink })));
    if (runtimeName === "Node") writeFileSync(join(runtime, "active"), version);
    if (process.env.PITHOS_TEST_BUN) symlinkSync(resolve(process.env.PITHOS_TEST_BUN), join(bin, "bun"));
    const launcher = join(scratch, "pi-launch");
    writeFileSync(launcher, readFileSync(new URL("../../../scripts/pi-launch", import.meta.url), "utf8")
        .replaceAll("/opt/pithos-commit", bundle)
        .replaceAll("/opt/pi-guild-runtime", runtime)
        .replaceAll("/usr/bin/node", process.execPath)
        .replaceAll("/opt/pi-npm/lib/node_modules/@earendil-works/pi-coding-agent/dist/cli.js", join(pkg, "dist/cli.js"))
        .replaceAll("/opt/pi-npm/bin/pi", join(pkg, "dist/bundle/cli.js")));
    const report = join(scratch, "report.jsonl");
    const result = spawnSync("sh", [launcher, "--offline", "--no-session", "--no-themes", "--no-prompt-templates", "--no-context-files",
        ...(explicit ? ["--no-extensions", "--no-skills", "--extension", join(bundle, "index.ts"), "--skill", join(bundle, "skills/conventional-commit/SKILL.md")] : []),
        "--extension", observer, ...args, "-p", ...(Array.isArray(prompt) ? prompt : [prompt]),
    ], {
        cwd,
        env: {
            PATH: `${bin}:${process.env.PATH}`,
            HOME: home, TMPDIR: scratch, PI_CODING_AGENT_DIR: agent,
            PI_OFFLINE: "1", PI_SKIP_VERSION_CHECK: "1", PITHOS_COMMIT_TEST_REPORT: report,
            TERM: "dumb", NO_COLOR: "1",
        },
        encoding: "utf8", timeout: 30_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    assert.doesNotMatch(result.stderr, /(?:failed to load extension|duplicate tool|extension.*error)/i);
    return { bundle, output: result.stdout + result.stderr, entries: readFileSync(report, "utf8").trim().split("\n").map((line) => JSON.parse(line)) };
}

function assertBundleOwner(entry, bundle) {
    assert.deepEqual(entry.commands.map(({ name }) => name).sort(), ["commit", "skill:conventional-commit"]);
    const command = entry.commands.find(({ name }) => name === "commit");
    const workflow = entry.commands.find(({ name }) => name === "skill:conventional-commit");
    assert.equal(realpathSync(command.sourceInfo.path), join(bundle, "index.ts"));
    assert.equal(realpathSync(workflow.sourceInfo.path), join(bundle, "skills/conventional-commit/SKILL.md"));
    assert.equal(entry.tools.length, 1);
    assert.equal(realpathSync(entry.tools[0].sourceInfo.path), join(bundle, "index.ts"));
    assert.ok(entry.active.includes("create_commit"));
}

function assertSingleOwner(entry) {
    assert.deepEqual(entry.commands.map(({ name }) => name).sort(), ["commit", "skill:conventional-commit"]);
    const command = entry.commands.find(({ name }) => name === "commit");
    const workflow = entry.commands.find(({ name }) => name === "skill:conventional-commit");
    assert.equal(command.sourceInfo.path, extension);
    assert.equal(workflow.sourceInfo.path, skill);
    assert.equal(entry.tools.length, 1);
    assert.equal(entry.tools[0].sourceInfo.path, extension);
    assert.ok(entry.active.includes("create_commit"));
}

for (const [name, executable, cli] of runtimes) {
    test(`Pi ${version} ${name}: launcher discovers the bundled workflow without Guild or explicit commit resources`, (t) => {
        const { bundle, entries, output } = launchNative(t, name, "/commit --help");
        assert.equal(entries.length, 1);
        assertBundleOwner(entries[0], bundle);
        assert.match(output, /Usage: \/commit \[instructions\]/);
    });

    test(`Pi ${version} ${name}: bundled skill help resolves the native skill link`, (t) => {
        const { bundle, entries, output } = launchNative(t, name, "/skill:conventional-commit --help");
        assertBundleOwner(entries[0], bundle);
        assert.match(output, /Usage: \/skill:conventional-commit \[instructions\]/);
    });

    test(`Pi ${version} ${name}: native discovery respects independent resource opt-outs`, (t) => {
        for (const [args, names, toolCount] of [
            [["--no-extensions"], ["skill:conventional-commit"], 0],
            [["--no-skills"], ["commit"], 1],
            [["--no-extensions", "--no-skills"], [], 0],
        ]) {
            const { entries } = launchNative(t, name, "/commit-test-reload", { args });
            assert.deepEqual(entries.map(({ reason }) => reason), ["startup", "reload"]);
            for (const entry of entries) {
                assert.deepEqual(entry.commands.map(({ name }) => name), names);
                assert.equal(entry.tools.length, toolCount);
                assert.equal(entry.active.includes("create_commit"), toolCount === 1);
            }
        }
    });

    test(`Pi ${version} ${name}: native settings can disable the bundled resources across reload`, (t) => {
        const { entries } = launchNative(t, name, "/commit-test-reload", {
            settings: ({ extensionLink, skillLink }) => ({ extensions: [`-${extensionLink}`], skills: [`-${skillLink}`] }),
        });
        assert.deepEqual(entries.map(({ reason }) => reason), ["startup", "reload"]);
        for (const entry of entries) {
            assert.deepEqual(entry.commands, []);
            assert.deepEqual(entry.tools, []);
            assert.ok(!entry.active.includes("create_commit"));
        }
    });

    test(`Pi ${version} ${name}: native explicit resource selection still works with automatic discovery disabled`, (t) => {
        const { bundle, entries } = launchNative(t, name, "/commit --help", { explicit: true });
        assertBundleOwner(entries[0], bundle);
    });

    test(`Pi ${version} ${name}: the bundled command respects tool selection`, (t) => {
        const { entries, output } = launchNative(t, name, "/commit", { args: ["--tools", "read"] });
        assert.deepEqual(entries[0].tools, []);
        assert.deepEqual(entries[0].active, ["read"]);
        assert.match(output, /create_commit is disabled/);
    });

    test(`Pi ${version} ${name}: default discovery reloads the bundled workflow without duplicates`, (t) => {
        const { bundle, entries } = launchNative(t, name, "/commit-test-reload");
        assert.deepEqual(entries.map(({ reason }) => reason), ["startup", "reload"]);
        entries.forEach((entry) => assertBundleOwner(entry, bundle));
    });

    if (process.env.PITHOS_TEST_MIGRATED_GUILD) {
        test(`Pi ${version} ${name}: migrated Guild and Pithos load together through native discovery`, (t) => {
            const { bundle, entries } = launchNative(t, name, "/commit-test-reload", {
                settings: () => ({ packages: [resolve(process.env.PITHOS_TEST_MIGRATED_GUILD)] }),
            });
            assert.deepEqual(entries.map(({ reason }) => reason), ["startup", "reload"]);
            for (const entry of entries) {
                assertBundleOwner(entry, bundle);
                assert.ok(entry.active.includes("guild_handover"));
            }
        });
    }

    if (process.env.PITHOS_TEST_PLAN_PACKAGE) {
        test(`Pi ${version} ${name}: real Plan mode protects the bundled workflow and restores tool selection`, (t) => {
            const packages = [resolve(process.env.PITHOS_TEST_PLAN_PACKAGE)];
            if (process.env.PITHOS_TEST_MIGRATED_GUILD) packages.push(resolve(process.env.PITHOS_TEST_MIGRATED_GUILD));
            const { bundle, entries, output } = launchNative(t, name, [
                "/plan", "/commit-test-snapshot", "/commit", "/commit-test-reload", "/commit-test-snapshot", "/commit",
                "/plan exit", "/commit-test-snapshot", "/commit",
            ], { settings: () => ({ packages }) });
            assertBundleOwner(entries[0], bundle);
            const snapshots = entries.filter(({ reason }) => reason === "snapshot");
            assert.equal(snapshots.length, 3);
            for (const entry of snapshots.slice(0, 2)) {
                assert.ok(!entry.active.includes("create_commit"));
                assert.ok(entry.active.includes("update_plan_draft"));
            }
            assertBundleOwner(snapshots[2], bundle);
            assert.equal((output.match(/commit is unavailable while Plan mode is active or indeterminate/gi) ?? []).length, 2);
            assert.match(output, /commit is unavailable because interactive approval is unavailable/i);
        });
    }

    test(`Pi ${version} ${name}: loads one local workflow and handles commit help`, (t) => {
        const { entries, output } = launch(t, executable, cli, "/commit --help");
        assert.equal(entries.length, 1);
        assertSingleOwner(entries[0]);
        assert.match(output, /Usage: \/commit \[instructions\]/);
    });

    test(`Pi ${version} ${name}: handles the skill help entry point`, (t) => {
        const { output } = launch(t, executable, cli, "/skill:conventional-commit --help");
        assert.match(output, /Usage: \/skill:conventional-commit \[instructions\]/);
    });

    test(`Pi ${version} ${name}: respects independent skill selection`, (t) => {
        const { entries, output } = launch(t, executable, cli, "/skill:conventional-commit --help", { loadSkill: false });
        assert.deepEqual(entries[0].commands.map(({ name }) => name), ["commit"]);
        assert.equal(entries[0].tools.length, 1);
        assert.match(output, /commit-test: skill help passed through/);
        assert.doesNotMatch(output, /Usage: \/skill:conventional-commit/);
    });

    test(`Pi ${version} ${name}: a selected skill does not activate its extension`, (t) => {
        const { entries, output } = launch(t, executable, cli, "/skill:conventional-commit --help", { loadExtension: false });
        assert.deepEqual(entries[0].commands.map(({ name }) => name), ["skill:conventional-commit"]);
        assert.deepEqual(entries[0].tools, []);
        assert.ok(!entries[0].active.includes("create_commit"));
        assert.match(output, /commit-test: skill help passed through/);
    });

    test(`Pi ${version} ${name}: honors explicit tool restrictions`, (t) => {
        for (const args of [["--tools", "read"], ["--exclude-tools", "create_commit"], ["--no-tools"]]) {
            const { entries, output } = launch(t, executable, cli, "/commit", { args });
            assert.deepEqual(entries[0].tools, []);
            assert.ok(!entries[0].active.includes("create_commit"));
            if (args[0] === "--tools") assert.deepEqual(entries[0].active, ["read"]);
            if (args[0] === "--no-tools") assert.deepEqual(entries[0].active, []);
            assert.match(output, /create_commit is disabled/);
        }
    });

    test(`Pi ${version} ${name}: refuses a resumed session's active or indeterminate Plan state`, (t) => {
        for (const planState of [{ active: true }, {}]) {
            const { output } = launch(t, executable, cli, "/commit", { planState });
            assert.match(output, /commit is unavailable while Plan mode is active or indeterminate/i);
        }
    });

    test(`Pi ${version} ${name}: refuses staging in print mode without approval UI`, (t) => {
        const { output } = launch(t, executable, cli, "/commit");
        assert.match(output, /commit is unavailable because interactive approval is unavailable/i);
    });

    test(`Pi ${version} ${name}: reloads the selected workflow without duplicating it`, (t) => {
        const { entries } = launch(t, executable, cli, "/commit-test-reload");
        assert.deepEqual(entries.map(({ reason }) => reason), ["startup", "reload"]);
        entries.forEach(assertSingleOwner);
    });
}
