import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import test from "node:test";
import register from "../pi-config/extensions/pithos-instructions.ts";

test("adds Pithos instructions without replacing existing prompt sections", () => {
  const handlers = new Map();
  register({ on: (name, handler) => handlers.set(name, handler) });
  assert.deepEqual([...handlers.keys()], ["before_agent_start"]);

  const sections = { preamble: "Pi defaults", project: "Project instructions" };
  const event = { systemPromptOptions: { sections } };
  const handler = handlers.get("before_agent_start");
  assert.equal(handler(event), undefined);
  assert.equal(sections.preamble, "Pi defaults");
  assert.equal(sections.project, "Project instructions");
  assert.match(sections.pithos, /# How to work with the user/);
  assert.match(sections.pithos, /## Scope and size/);
  assert.match(sections.pithos, /\[Guessing\]/);
  // The path is baked by `COPY pi-config/ /opt/pi-defaults/` in Dockerfile.base.
  assert.match(sections.pithos, /\/opt\/pi-defaults\/common-issues\.md/);
  assert.ok(existsSync(new URL("../pi-config/common-issues.md", import.meta.url)));
  assert.match(sections.pithos, /Flag material security, data-loss, and compatibility risks, then let the user/);
  // Personal tone and writing style live in the host's global ~/.pi/agent/AGENTS.md, not the image.
  assert.doesNotMatch(sections.pithos, /Communication Style|Writing style|B2 level|\bme\b/i);

  const first = sections.pithos;
  handler(event);
  assert.equal(sections.pithos, first, "repeated runs must not duplicate instructions");
});
