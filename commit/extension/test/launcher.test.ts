import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";

const launcherSource = new URL("../../../scripts/pi-launch", import.meta.url);

function fixture(t: TestContext) {
	const root = mkdtempSync(join(tmpdir(), "pithos-commit-launcher-"));
	t.after(() => rmSync(root, { recursive: true, force: true }));
	const home = join(root, "home");
	const agent = join(home, ".pi/agent");
	const bundle = join(root, "bundle");
	const runtime = join(root, "runtime");
	const bin = join(root, "bin");
	const extensionLink = join(agent, "extensions/pithos-commit");
	const skillLink = join(home, ".agents/skills/conventional-commit");
	const settings = join(agent, "settings.json");
	for (const directory of [agent, join(bundle, "src"), join(bundle, "skills/conventional-commit"), runtime, bin]) {
		mkdirSync(directory, { recursive: true });
	}
	for (const file of ["index.ts", "src/commit.ts", "src/plan-state.ts", "skills/conventional-commit/SKILL.md"]) {
		writeFileSync(join(bundle, file), `fixture ${file}\n`);
	}
	const savedSettings = '{"theme":"dark","extensions":["-user.ts"],"skills":[]}\n';
	writeFileSync(settings, savedSettings);
	for (const executable of ["node", "bun"]) {
		writeFileSync(join(bin, executable), `#!/bin/sh\nprintf '%s\\n' '${executable}' "$@"\n`, { mode: 0o755 });
	}
	const script = join(root, "pi-launch");
	writeFileSync(script, readFileSync(launcherSource, "utf8")
		.replaceAll("/opt/pithos-commit", bundle)
		.replaceAll("/opt/pi-guild-runtime", runtime)
		.replaceAll("/usr/bin/node", join(bin, "node")));
	function launch(args: string[] = []) {
		return spawnSync("sh", [script, ...args], {
			cwd: root,
			env: { HOME: home, PATH: `${bin}:/usr/bin:/bin` },
			encoding: "utf8",
		});
	}
	return { root, home, agent, bundle, runtime, extensionLink, skillLink, settings, savedSettings, launch };
}

// The launcher only runs in the Linux image and relies on GNU `ln -T`; BSD ln (macOS) has no -T.
const gnuLn = spawnSync("ln", ["--version"], { encoding: "utf8" }).stdout?.includes("GNU") ?? false;

test("the shared launcher exposes the image-owned workflow in both runtime routes without changing settings or arguments", { skip: gnuLn ? false : "needs GNU ln -T (Linux image only)" }, (t) => {
	const f = fixture(t);
	const args = ["--no-skills", "--tools", "read", "--", "literal --extension x"];
	for (const route of ["bun", "node"]) {
		if (route === "node") writeFileSync(join(f.runtime, "active"), "fixture\n");
		const result = f.launch(args);
		assert.equal(result.status, 0, result.stderr);
		const cli = route === "node" ? "/opt/pi-npm/lib/node_modules/@earendil-works/pi-coding-agent/dist/cli.js" : "/opt/pi-npm/bin/pi";
		assert.deepEqual(result.stdout.trimEnd().split("\n"), [route, cli, ...args]);
		assert.ok(existsSync(f.extensionLink));
		assert.equal(readlinkSync(f.extensionLink), f.bundle);
		assert.equal(readlinkSync(f.skillLink), join(f.bundle, "skills/conventional-commit"));
		assert.equal(readFileSync(f.settings, "utf8"), f.savedSettings);
	}
	writeFileSync(join(f.bundle, "index.ts"), "next image\n");
	assert.equal(readFileSync(join(f.extensionLink, "index.ts"), "utf8"), "next image\n");
});

test("an existing user resource is not overwritten", (t) => {
	const f = fixture(t);
	mkdirSync(f.skillLink, { recursive: true });
	const userSkill = join(f.skillLink, "SKILL.md");
	writeFileSync(userSkill, "user skill\n");
	const result = f.launch();
	assert.notEqual(result.status, 0);
	assert.match(result.stderr, /cannot expose bundled commit resource/);
	assert.equal(result.stdout, "");
	assert.equal(readFileSync(userSkill, "utf8"), "user skill\n");
	assert.equal(readFileSync(f.settings, "utf8"), f.savedSettings);
});

test("redirected resource directories are refused before creating links", (t) => {
	const f = fixture(t);
	const outside = join(f.root, "outside");
	mkdirSync(outside);
	for (const directory of [join(f.agent, "extensions"), join(f.home, ".agents")]) {
		symlinkSync(outside, directory, "dir");
		const result = f.launch();
		assert.notEqual(result.status, 0);
		assert.match(result.stderr, /symlinked directory/);
		assert.equal(result.stdout, "");
		assert.ok(!existsSync(join(outside, "pithos-commit")));
		assert.ok(!existsSync(join(outside, "skills")));
		rmSync(directory);
	}
});

test("an incomplete bundle fails before invoking Pi", (t) => {
	const f = fixture(t);
	rmSync(join(f.bundle, "src/plan-state.ts"));
	const result = f.launch();
	assert.notEqual(result.status, 0);
	assert.match(result.stderr, /incomplete bundled commit workflow/);
	assert.equal(result.stdout, "");
	assert.ok(!existsSync(f.extensionLink));
	assert.ok(!existsSync(f.skillLink));
});

test("the bare base launcher can still run without the project bundle", (t) => {
	const f = fixture(t);
	rmSync(f.bundle, { recursive: true });
	const result = f.launch(["--help"]);
	assert.equal(result.status, 0, result.stderr);
	assert.deepEqual(result.stdout.trimEnd().split("\n"), ["bun", "/opt/pi-npm/bin/pi", "--help"]);
	assert.ok(!existsSync(f.extensionLink));
	assert.ok(!existsSync(f.skillLink));
});
