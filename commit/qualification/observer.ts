import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { appendFileSync, existsSync, lstatSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

// Test fixture only. Record what the real Pi process sees, without changing its tools or approval.
function version(path: string): string | null {
    return existsSync(path) ? JSON.parse(readFileSync(path, "utf8")).version : null;
}

function record(ctx: ExtensionContext, data: object) {
    appendFileSync(join(ctx.cwd, ".pi", "wt-baseline.jsonl"), JSON.stringify(data) + "\n");
}

function planState(ctx: ExtensionContext): string {
    const entry = [...ctx.sessionManager.getBranch()].reverse().find(item => item.type === "custom" && item.customType === "plan-theme-state");
    if (!entry) return "inactive";
    const active = entry.type === "custom" && (entry.data as { active?: unknown } | undefined)?.active;
    return typeof active === "boolean" ? (active ? "active" : "inactive") : "indeterminate";
}

export default function (pi: ExtensionAPI) {
    pi.on("session_start", (event, ctx) => record(ctx, { kind: "session-start", reason: event.reason }));
    pi.registerCommand("worktree-baseline-snapshot", {
        description: "Record the disposable worktree acceptance fixture's current state",
        async handler(label, ctx) {
            const gitVersion = await pi.exec("git", ["--version"], { cwd: ctx.cwd });
            const status = await pi.exec("git", ["--no-optional-locks", "status", "--short"], { cwd: ctx.cwd });
            const metadata = await pi.exec("git", ["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"], { cwd: ctx.cwd });
            const dotGit = join(ctx.cwd, ".git");
            const pointer = lstatSync(dotGit).isFile() ? readFileSync(dotGit, "utf8") : null;
            const target = pointer?.trim().match(/^gitdir: (\/.*)$/)?.[1];
            const mounts = readFileSync("/proc/self/mountinfo", "utf8").trim().split("\n").map(line =>
                line.split(" ")[4].replace(/\\([0-7]{3})/g, (_, digits) => String.fromCharCode(parseInt(digits, 8))));
            const packages = Object.fromEntries(["guild", "atlas", "plan", "telos"].map(name => [name,
                version(join(homedir(), ".pi/agent/npm/node_modules/@pithos-kit", name, "package.json"))]));
            const commands = pi.getCommands().map(({ name, sourceInfo }) => ({ name, path: sourceInfo?.path ?? null }));
            const selected = (predicate: (name: string) => boolean) => commands.filter(command => predicate(command.name))
                .map(command => ({ name: command.name, path: command.path ? realpathSync(command.path) : null }));
            record(ctx, {
                kind: "snapshot", label: label.trim(), cwd: ctx.cwd, mode: ctx.mode, hasUI: ctx.hasUI,
                pi: version("/opt/pi-npm/lib/node_modules/@earendil-works/pi-coding-agent/package.json"),
                runtime: process.versions.bun ? `bun ${process.versions.bun}` : `node ${process.versions.node}`,
                packages, gitVersion: gitVersion.stdout.trim(), status, metadata, pointer,
                pointerVisible: Boolean(target && existsSync(target)), mounts, planState: planState(ctx),
                commands: selected(name => name === "commit" || name === "skill:conventional-commit" || /^commit:\d+$/.test(name)),
                companionCommands: selected(name => /^(?:guild|pithos|plan|tasks)(?::\d+)?$/.test(name)),
                tools: pi.getAllTools().filter(({ name }) => name === "create_commit")
                    .map(({ name, sourceInfo }) => ({ name, path: sourceInfo?.path ? realpathSync(sourceInfo.path) : null })),
                active: pi.getActiveTools(),
            });
            ctx.ui.notify(`Recorded fixture snapshot: ${label.trim()}`, "info");
        },
    });
    pi.on("tool_result", (event, ctx) => {
        if (event.toolName !== "create_commit") return;
        record(ctx, { kind: "commit-result", message: event.input.message, noVerify: event.input.noVerify ?? false,
            details: event.details, isError: event.isError });
    });
}
