import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { appendFileSync } from "node:fs";

// Fixture only. Inspect public Pi registrations without sending a model request.
export default function (pi: ExtensionAPI) {
	function snapshot(reason: string) {
		appendFileSync(process.env.PITHOS_COMMIT_TEST_REPORT!, JSON.stringify({
			reason,
			commands: pi.getCommands().filter(({ name }) => name === "commit" || name === "skill:conventional-commit" || /^commit:\d+$/.test(name)),
			tools: pi.getAllTools().filter(({ name }) => name === "create_commit"),
			active: pi.getActiveTools(),
		}) + "\n");
	}
	pi.on("session_start", (event) => snapshot(event.reason));
	pi.registerCommand("commit-test-snapshot", {
		description: "Record the test session's current resource selection",
		async handler() { snapshot("snapshot"); },
	});
	// Observe help that the tested extension did not consume, without a model call.
	pi.on("input", (event) => {
		if (process.env.PITHOS_COMMIT_TEST_CAPTURE_FALLTHROUGH !== "1" || event.text.trim() !== "/skill:conventional-commit --help") return undefined;
		console.log("commit-test: skill help passed through");
		return { action: "handled" };
	});
	pi.registerCommand("commit-test-reload", {
		description: "Reload the isolated test session",
		async handler(_args, ctx) {
			await ctx.reload();
		},
	});
}
