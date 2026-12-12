# Troubleshooting Pi Stuck on `Working…`

Use this runbook when Pi remains on `Working…`, stops after a tool result, or a non-interactive `-p` command appears silent.

## Startup: settings.json permission denied

Older launchers could let Docker create `/home/pi/.pi/agent` as root when
mounting project sessions beneath it. Pi then failed to create `settings.json`.
The launcher now initializes the named home volume before attaching host mounts,
and repairs root-owned structural directories on existing volumes automatically.
The session itself still runs as `501:20`; settings, credentials, transcripts,
and host file permissions are not changed by initialization.

If startup reports `cannot initialize home volume`, inspect the named volume in
the error. Symlink/non-directory ancestors, unexpected directory owners, or
restrictive existing modes require deliberate correction. Initialization does
not recursively chown files or relax permissions; do not delete the volume or
make it world-writable. A separately bind-mounted settings file must also be
writable by the session user.

Developers can run the daemon-backed regression against a local Pithos image:

```bash
PITHOS_TEST_IMAGE=pithos:your-project cargo test --lib docker_home_initialization -- --ignored
```

## Quick triage

1. Do not submit another prompt while the current turn is unfinished.
2. [Record the session and runtime state](#1-record-the-current-state).
3. [Check whether the session is progressing](#2-decide-whether-the-process-is-progressing).
4. [Run the three isolation tests](#3-run-the-isolation-ladder) with the same provider and model.
5. If the tests pass, [restart Pi](#6-restart-pi-correctly) and [recover from the last known-good entry](#7-recover-an-unfinished-session-branch).

## Important distinctions

`Working…` is a symptom, not proof that:

- the session file is corrupted;
- the context window is exhausted;
- an extension is blocking Pi;
- the selected model is unavailable.

Diagnose each layer independently before modifying or replacing a session.

Pi print mode (`-p`) prints the final response, not continuous progress. A command can appear silent while the model is reasoning or calling tools.

## 1. Record the current state

If the TUI is responsive, run:

```text
/session
/pithos doctor
```

Record:

- session ID and file;
- active Pi version;
- Pi version configured for the next Pithos build;
- provider, model, and reasoning level;
- approximate context usage;
- the last visible tool or response.

If `Pi active` and `Pi configured for rebuild` differ, rebuild or recreate the Pithos environment before investigating further. Configuration changes describe a future image; they do not replace the running Pi process.

After rebuilding, verify again:

```text
/pithos doctor
```

## 2. Decide whether the process is progressing

By default, Pithos stores Pi sessions on the host in `.pi/sessions/` through
its workspace mount, in a working-directory subdirectory. Inspect them without
Docker:

```bash
find .pi/sessions -type f -name '*.jsonl'
stat '.pi/sessions/<encoded-cwd>/<session>.jsonl'
wc -l '.pi/sessions/<encoded-cwd>/<session>.jsonl'
```

Use `/session` to identify the affected file rather than assuming the newest file
belongs to this run. Explicit Pi session-path overrides can use another location.
With `sessions.storage: volume`, the default session root remains in
`pithos-home-<project>`. In that mode, list active containers from a host terminal:

```bash
docker ps --filter name=pithos- --format '{{.Names}}'
```

Use the absolute session path reported by `/session` to inspect the file inside the affected container:

```bash
docker exec <container-name> stat '<absolute-session-file>'
docker exec <container-name> wc -l '<absolute-session-file>'
```

If the TUI is unavailable, locate the most recently modified session as a candidate, then confirm that it belongs to the affected run:

```bash
docker exec <container-name> sh -lc '
find "$HOME/.pi/agent/sessions" -type f -name "*.jsonl" \
  -printf "%T@ %p\n" | sort -nr | head -n 1
'
```

Run the `stat` and `wc` checks again after a short interval.

If `/session` reports a path under the mounted project, such as `<project path>/.pi/sessions`, it is the same path on the host and can be inspected there directly.

- A changing timestamp or line count means the agent is progressing through tool calls.
- No change does not immediately prove a hang: Pi persists assistant messages only after a model turn completes.
- No change beyond the configured absolute provider timeout indicates a likely stalled provider turn.

Avoid repeatedly submitting new prompts while a turn is unfinished. This creates consecutive unanswered user messages and makes later diagnosis harder.

### Optional: observe a diagnostic rerun in JSON mode

Print mode intentionally withholds intermediate output. For a diagnostic rerun, `--mode json` emits live model, turn, and tool events:

```bash
pithos run -- pi \
  --no-session \
  --mode json \
  "Reply with exactly JSON_OK" |
  jq -c 'select(
    .type == "turn_start" or
    .type == "message_update" or
    .type == "tool_execution_start" or
    .type == "tool_execution_end" or
    .type == "turn_end" or
    .type == "agent_end"
  )'
```

Add the isolation flags from the relevant test below when needed. JSON mode does not expose progress from an already-running print-mode process; it is an alternative for a new diagnostic run.

### Session storage startup or migration errors

- The broker mode of older Pithos versions may have saved sessions directly in
  `.pi/sessions/` instead of a working-directory subdirectory. Those files are not deleted or moved.
  Stop other writers to the session and run
  `pithos --pi --session-dir .pi/sessions --resume` to list them.
  Switch the picker to All if the recorded cwd differs, or open the original
  file with `pithos --pi --session`.
- Check `pithos info` for the configured default storage. Volume history is not
  automatically copied: build the project image, stop writers, then run
  `pithos sessions migrate` (or `--merge` to skip existing destination files).
- Migration refuses running containers using the legacy volume. Keep all writers
  stopped throughout import; this is not a live snapshot or synchronization tool.
- A session directory or `.pi` symlink is rejected. Use real directories; custom
  `.pi/sessions/.gitignore` content is preserved but must match the safeguard
  (`*` followed by `!.gitignore`) before project-mode launch.
- On Linux, a host-owned mode-0700 directory may not be writable by container
  UID/GID `501:20`. Arrange deliberate ownership/access or select
  `sessions: {storage: volume}`. Do not use world-writable permissions.
- SELinux labeling and Docker Desktop file-sharing policies may block the mount
  even when Unix permissions look correct. No automatic relabeling is performed.
- Avoid cloud-sync and network-filesystem writers during a run or migration.
  Host paths are on the Docker daemon machine; remote Docker contexts are not
  automatically supported by this local-host storage design.
- Git ignore rules do not remove already tracked transcripts or prevent other
  software from uploading them. Sessions may contain secrets; review before sharing.

## 3. Run the isolation ladder

Run these checks from the project directory on the host.

The examples use `openai-codex` and `gpt-5.4-mini` as a known baseline. If that provider or model is unavailable to you, substitute an authenticated, known-good pair. Record the substitution and use the same provider, model, and thinking level for all three tests so the results remain comparable.

### A. Minimal provider test

This removes sessions, project context, skills, prompts, extensions, and tools:

```bash
pithos run -- pi \
  --no-session \
  --no-extensions \
  --no-skills \
  --no-prompt-templates \
  --no-context-files \
  --no-tools \
  --provider openai-codex \
  --model gpt-5.4-mini \
  --thinking off \
  -p "Reply with exactly OK"
```

Expected result:

```text
OK
```

If this fails or hangs, investigate the Pi runtime, authentication, network, or provider transport before touching session files.

### B. Extension and tool-continuation test

This loads project extensions and verifies that Pi can continue after a tool result:

```bash
pithos run -- pi \
  --no-session \
  --approve \
  --no-skills \
  --no-prompt-templates \
  --no-context-files \
  --tools bash \
  --provider openai-codex \
  --model gpt-5.4-mini \
  --thinking off \
  -p "Use bash to run printf TOOL_OK, then reply with exactly DONE"
```

Expected result:

```text
DONE
```

A delay of several seconds is normal because this requires container startup and at least two model turns.

If test A passes but test B fails, investigate extension lifecycle hooks or tool-result handling.

### C. Affected-session test

This forks the affected session, then loads the fork while removing extensions, context files, prompts, skills, and tools:

```bash
pithos run -- pi \
  --fork <session-id> \
  --no-extensions \
  --no-skills \
  --no-prompt-templates \
  --no-context-files \
  --no-tools \
  --provider openai-codex \
  --model gpt-5.4-mini \
  --thinking off \
  -p "Reply with exactly SESSION_OK"
```

Expected result:

```text
SESSION_OK
```

This creates a diagnostic session file and appends the test turn only to that fork. The affected session remains unchanged. Delete the diagnostic fork from `/resume` after troubleshooting if it is no longer needed.

## 4. Interpret the results

| Minimal test | Extension/tool test | Session test | Likely fault boundary |
|---|---|---|---|
| Fails | Not relevant | Not relevant | Runtime, authentication, network, or provider |
| Passes | Fails | Not relevant | Extension hook or tool continuation |
| Passes | Passes | Fails | Session branch or context |
| Passes | Passes | Passes | Intermittent provider turn or workload-specific behavior |

Passing all three tests rules out deterministic session corruption and basic extension failure. A complex agent run can still encounter an intermittent provider stream that never reaches terminal completion.

## 5. Bound stalled provider requests

`httpIdleTimeoutMs` is not an absolute request deadline. Stream traffic or heartbeats may keep resetting an idle timeout even when useful progress has stopped.

Pithos leaves request timeouts to Pi. When `retry.provider.timeoutMs` is absent, Pi uses `httpIdleTimeoutMs`, normally 300000 ms (five minutes). Pithos does not remove existing timeout overrides. It still fills in a missing `retry.provider.maxRetries` with `0` to avoid hidden provider retries.

To return an existing project to the standard timeout, edit `~/.pi/agent/settings.json` inside its container. Remove `timeoutMs` from `retry.provider` and, if you also want Pi's standard idle timeout, remove `httpIdleTimeoutMs`. Keep unrelated settings.

When Pithos creates the file, its retry defaults are:

```json
{
  "retry": {
    "enabled": true,
    "maxRetries": 1,
    "baseDelayMs": 2000,
    "provider": {
      "maxRetries": 0,
      "maxRetryDelayMs": 60000
    }
  }
}
```

Notes:

- `provider.timeoutMs` bounds each provider attempt.
- `retry.maxRetries` controls Pi’s agent-level retries.
- `retry.provider.maxRetries` should normally remain `0`; provider-internal retries can hide long waits from Pi.
- More retries improve resilience but increase the maximum time before failure is reported.
- Choose a timeout large enough for the selected model and reasoning level.

To set a different deadline for one project — a slow model or a heavy reasoning level — set it by hand. The value survives later starts:

```bash
pithos run -- sh -lc '
f="$HOME/.pi/agent/settings.json"
t="$(mktemp)"
jq ".retry.provider.timeoutMs = 300000" "$f" > "$t" && mv "$t" "$f"
'
```

Restart Pi after changing settings.

## 6. Restart Pi correctly

Stop any stuck one-shot command with Ctrl+C.

Exit an interactive Pi process with:

```text
/quit
```

Alternatively, press Ctrl+C twice.

Start a new process in the same project and resume the saved session:

```bash
pithos run -- pi \
  --session <session-id>
```

Add `--session-dir <dir>` if the session was stored outside the current default
working-directory subdirectory, such as a session saved by older Pithos
versions' broker mode in the project session root, or an explicitly configured
custom directory.

Restarting Pi reloads settings and discards stale in-memory request or cancellation state. It does not alter the persisted session.

## 7. Recover an unfinished session branch

Prefer Pi’s session tools over manual JSONL editing:

1. Abort the active request with Escape.
2. Open `/tree`.
3. Select the last known-good assistant or tool-result entry.
4. Continue from that point with a bounded instruction.

For a large session, compact it:

```text
/compact Preserve the goal, decisions, completed edits, failures, and exact next steps.
```

If recovery remains unreliable:

- preserve the original JSONL file;
- create a clean session;
- provide the approved plan path and current working-tree state;
- inspect `git diff` before making further changes.

Do not repeatedly append `continue` or test prompts to an unfinished branch.

## 8. Use bounded prompts during recovery

Avoid an open-ended prompt such as:

```text
continue
```

Start with one observable step:

```text
Run the current package tests and report failures. Do not modify files.
```

Then proceed with small implementation steps. Temporarily using a lower reasoning level can also reduce time-to-first-result while diagnosing transport behavior.

## 9. Enable diagnostics

Pithos Kit extension logging is disabled by default. Enable JSONL logging for one run with:

```bash
pithos run -- env \
  PITHOS_LOG_LEVEL=info \
  PITHOS_LOG_DIR=.pi/logs \
  pi
```

For repeated runs, reuse the command above or save it in a host-side shell script
containing only non-secret configuration. Pithos no longer imports `.env`, and
exporting these variables on the host alone does not forward them into the
container. The explicit `env` command sets them for Pi after container startup.

Pithos mounts the project directory as the working directory, so `.pi/logs` inside
the container is the project's own `.pi/logs` on the host, readable without
`docker exec`. Removing environment import does not hide a `.env` left in that
mount; keep real secret files outside all Pithos mounts.

Use `debug` only when additional breadcrumbs are required; to combine all package
events in one file, replace `PITHOS_LOG_DIR` with `PITHOS_LOG_FILE`:

```bash
pithos run -- env \
  PITHOS_LOG_LEVEL=debug \
  PITHOS_LOG_FILE=.pi/pithos-kit.jsonl \
  pi
```

Logs are bounded and redact secret-like fields, but can contain project paths and operational metadata. Remove the variables and delete the logs when troubleshooting is complete; do not commit diagnostic logs.

## 10. Report the incident accurately

Separate confirmed evidence from inference.

A useful report includes:

- active Pi version;
- provider, model, reasoning level, and transport;
- timeout and retry settings;
- last persisted session entry;
- whether each isolation test passed;
- whether the session file continued changing;
- exact terminal error, such as `WebSocket error`;
- approximate duration before abort or timeout.

If all isolation tests pass but complex runs still stall, describe the issue as:

> An intermittent provider turn failed to reach terminal completion through Pi.

Do not claim session corruption, an extension defect, or a provider outage without evidence isolating that component.
