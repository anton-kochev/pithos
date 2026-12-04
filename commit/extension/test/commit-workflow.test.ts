import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import { buildCommitPrompt } from "../src/commit.ts";

const skillPath = new URL("../skills/conventional-commit/SKILL.md", import.meta.url);

function assertConventionalCommitGuidance(content: string): void {
	assert.match(content, /<type>\[optional scope\]: <subject>/);
	assert.match(content, /lowercase, no period, ≤?72 chars/i);
	assert.match(content, /breaking change/i);
	assert.match(content, /default to a subject line only/i);
}

function assertSourceMessageGuidance(content: string): void {
	const subject = content.split("### Subject (mandatory)")[1].split("### Description paragraph")[0];
	assert.match(subject, /\|\s*`fix`\s*\|\s*problem, declarative/i);
	assert.match(subject, /\|\s*everything else\s*\|\s*value, imperative/i);
	assert.match(subject, /changelog[^.]*section heading/i);

	const description = content.split("### Description paragraph (optional)")[1].split("### Bullet points")[0];
	assert.match(description, /for a `fix`, what value the fix adds; for other types, what problem prompted the change/i);
	assert.match(description, /clear, non-obvious answer/i);

	const analysis = content.split("**Analyze staged changes**")[1].split("5. **Request mandatory interactive confirmation")[0];
	assert.match(analysis, /primary type[^\n]*\n\s*- subject framed for that type: the symptom for `fix`, the added value for everything else/i);

	const rules = content.split("## Rules")[1].split("## Examples")[0];
	assert.match(rules, /`fix` names the problem[^\n]*every other type names the value/i);
	assert.match(rules, /subject[^\n]*changelog[^\n]*heading/i);
	assert.doesNotMatch(content, /primary goal: answer "what problem does this change solve\?"|subject answers "what problem does this solve\?"|use that as the subject/i);
	assert.match(content, /technical details[^.]*explain[^.]*why/i);

	const examples = content.split("## Examples")[1];
	const subjects = [...examples.matchAll(/```plain\n([^\n]+)/g)].map((match) => match[1]);
	assert.ok(subjects.includes("docs: add missing setup step to README"));
	assert.ok(subjects.includes("fix(auth): users locked out after password reset"));
	assert.ok(subjects.includes("feat(api): add date-range filter to enrichment results query"));
	assert.ok(subjects.includes("feat(api)!: wrap enrichment responses in a JSON envelope with errors"));
	for (const line of subjects) assert.ok(line.length <= 72, `Commit header exceeds 72 characters: ${line}`);
}

function assertContextBasedStagingWorkflow(content: string): void {
	assert.match(content, /git status --short\s*\n\s*git diff\s*\n\s*git diff --cached/);
	assert.match(content, /if files are already staged, commit only staged files/i);
	assert.match(content, /current conversation[^.]*task context/i);
	assert.match(content, /before any `git add`[^.]*inspect each candidate file's diff/i);
	assert.match(content, /mixed-scope|unrelated hunks/i);
	assert.match(content, /do not[^.]*stage[^.]*whole file/i);
	assert.match(content, /ambiguous[^.]*confirm/i);
	assert.match(content, /git add -- <relevant-files>/);
	assert.match(content, /do not stage unrelated untracked files, generated files[^.]*session/i);
}

function assertInteractiveCommitApproval(content: string): void {
	assert.match(content, /call\s+`create_commit`/i);
	assert.match(content, /mandatory interactive confirmation/i);
	assert.match(content, /commit message[^.]*staged file(?: list|s)/i);
	assert.match(content, /does not[^.]*display[^.]*(?:patch|diff)[^.]*content/i);
	assert.match(content, /inspect[^.]*complete cached diff[^.]*before calling[^.]*tool/i);
	assert.match(content, /exact staged tree|exact staged snapshot/i);
	assert.match(content, /capture[^.]*HEAD[^.]*index tree/i);
	assert.match(content, /symbolic[^.]*ref name[^.]*detached/i);
	assert.match(content, /same-tip[^.]*branch/i);
	assert.match(content, /before (?:anything is )?displayed/i);
	assert.match(content, /immutable Git objects/i);
	assert.match(content, /rechecks?[^.]*HEAD[^.]*index tree/i);
	assert.match(content, /non-cancellable[^.]*critical section/i);
	assert.match(content, /--cleanup=verbatim/);
	assert.doesNotMatch(content, /compare-and-swap|\bCAS\b|update-ref/i);
	assert.match(content, /captured[^.]*exact ref|exact[^.]*captured ref/i);
	assert.match(content, /HEAD identity[^.]*changes?[^.]*ordinary success/i);
	assert.match(content, /detached HEAD[^.]*manual reconciliation/i);
	assert.match(content, /never[^.]*discard[^.]*intervening commit/i);
	assert.match(content, /controlled workflow[^.]*does not attempt[^.]*(?:ref )?(?:recovery|rollback)/i);
	assert.match(content, /Git or hooks[^.]*advanced[^.]*captured target/i);
	assert.match(content, /inspect[^.]*before retrying[^.]*duplicate/i);
	assert.doesNotMatch(content, /HEAD was (?:never |not )?rewritten/i);
	assert.match(content, /active merge[^.]*before[^.]*confirmation/i);
	assert.match(content, /(?:resolve|complete)[^.]*merge[^.]*outside[^.]*controlled[^.]*workflow/i);
	assert.doesNotMatch(content, /(?:model|agent)[^.]*direct[^.]*shell[^.]*commit/i);
	assert.match(content, /never run\s+`git commit`\s+directly/i);
	assert.match(content, /declines?[^.]*staged changes[^.]*intact/i);
	assert.doesNotMatch(content, /git commit -m/);
}

function assertNoVerifyPolicy(content: string): void {
	assert.match(content, /never[^.]*`--no-verify`[^.]*unless explicitly requested/i);
	assert.match(content, /`noVerify:\s*true`[^.]*only[^.]*explicit/i);
	assert.match(content, /confirmation[^.]*hooks[^.]*bypass/i);
	assert.match(content, /never[^.]*direct[^.]*shell/i);
}

function stripFrontmatter(content: string): string {
	return content.replace(/^---\n[\s\S]*?\n---\n+/, "");
}

describe("Pithos Conventional Commit workflow", () => {
	it("requires an available commit tool and approval before staging, including direct skill use", () => {
		const guidance = buildCommitPrompt("").split("## Workflow")[1].split("1. **Inspect repository state**")[0];
		assert.match(guidance, /before staging[^.]*`create_commit`[^.]*available[^.]*Plan mode[^.]*inactive/i);
		assert.match(guidance, /stop if[^.]*tool or interactive approval[^.]*unavailable[^.]*Plan mode[^.]*active or indeterminate/i);
	});

	it("builds /commit turns from semantically complete context-based guidance", () => {
		const skill = readFileSync(skillPath, "utf8");
		const prompt = buildCommitPrompt("Dashboard changes");

		assertConventionalCommitGuidance(prompt);
		assertSourceMessageGuidance(prompt);
		assertContextBasedStagingWorkflow(prompt);
		assertInteractiveCommitApproval(prompt);
		assertNoVerifyPolicy(prompt);
		assert.match(prompt, /Dashboard changes/);
		assert.ok(prompt.startsWith(stripFrontmatter(skill).trim()));
	});
});
