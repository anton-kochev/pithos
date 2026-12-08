#!/usr/bin/env python3
"""Inert WT-04 native Mac dialog probe. No Git, Docker, model, IPC or commit authority."""
import argparse
from dataclasses import asdict, dataclass, replace
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile


@dataclass(frozen=True)
class Proposal:
    checkout: str
    branch: str
    parent: str
    tree: str
    message: str
    files: tuple


CASES = {
    "approve": ("approved", "Scroll through the full file list and message, then click Approve test only."),
    "decline": ("declined", "Check the changed branch, then click Decline."),
    "close": ("closed", "Check the changed tree, then close the window with the red close button."),
    "escape": ("declined", "Check the changed message, then press Escape."),
    "timeout": ("timeout", "Do not interact with this window; it must disappear after eight seconds."),
}


def proposal_for(case):
    # Fixed synthetic inputs. Never discover a repository or accept a proposal from Pi.
    message = "test: qualify host-native commit review\n\n" + "\n".join(
        f"Review line {i:02d}: preserve staged scope and unrelated working changes in this synthetic proposal."
        for i in range(32)) + "\nFinal message line: beyond the initial scroll position.\n"
    files = (("M", "src/first change.rs"), ("D", "docs/obsolete.txt"),
             *(("A", f"fixtures/sample-{i:02d}.txt") for i in range(36)),
             ("M", "docs/final-review.txt"))
    base = Proposal("/synthetic/pithos-review/api-a", "refs/heads/feature-a", "1" * 40, "2" * 40,
                    message, files)
    if case == "approve":
        return base
    if case == "decline":
        return replace(base, branch="refs/heads/feature-b")
    if case == "close":
        return replace(base, tree="3" * 40)
    if case == "escape":
        return replace(base, message=base.message + "Changed message for the Escape check.\n")
    if case == "timeout":
        return replace(base, checkout="/synthetic/pithos-review/api-b", parent="4" * 40)
    raise ValueError(f"Unknown synthetic case: {case}")


def display_text(proposal):
    files = "\n".join(f"{status} {json.dumps(path, ensure_ascii=False)}" for status, path in proposal.files)
    return ("SYNTHETIC REVIEW — NO COMMIT WILL BE CREATED\n\n"
            f"Worktree: {proposal.checkout}\nBranch: {proposal.branch}\n"
            f"Parent: {proposal.parent}\nTree: {proposal.tree}\n\n"
            f"Staged files ({len(proposal.files)}):\n{files}\n--- END OF STAGED FILES ---\n\n"
            f"Commit message:\n{proposal.message}\n--- END OF MESSAGE ---\n")


def proposal_digest(proposal):
    # Evidence identity only, never an authorization token.
    return hashlib.sha256(json.dumps(asdict(proposal), ensure_ascii=False, sort_keys=True,
                                    separators=(",", ":")).encode()).hexdigest()


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate evidence field: {key}")
        result[key] = value
    return result


def verify_presenter(proposal, stdout, exit_code):
    require(exit_code in (None, 0), "Native presenter failed")
    try:
        events = [json.loads(line, object_pairs_hook=unique_object) for line in stdout.splitlines()]
    except (ValueError, TypeError) as error:
        raise RuntimeError("Invalid native presenter evidence") from error
    ready = {"event": "ready", "displayed": display_text(proposal)}
    require(events and events[0] == ready, "Missing or different displayed proposal")
    if exit_code is None:
        require(events == [ready], "Unexpected result in timed-out presenter")
        return "timeout"
    require(len(events) == 2 and isinstance(events[1], dict), "Expected one native dialog outcome")
    outcome = events[1].get("outcome")
    require(outcome in ("approved", "declined", "closed", "cancelled")
            and events[1] == {"event": "outcome", "outcome": outcome}, "Invalid native dialog outcome")
    return outcome


def present(helper, proposal, case):
    # Files retain partial bytes even if the helper fails, times out or is interrupted.
    exit_code = None
    failure = None
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        try:
            result = subprocess.run([str(helper)], input=display_text(proposal).encode("utf-8"),
                                    stdout=out, stderr=err, timeout=8 if case == "timeout" else 180)
            exit_code = result.returncode
        except subprocess.TimeoutExpired:
            pass  # subprocess.run has killed and reaped the test helper.
        except (KeyboardInterrupt, OSError, subprocess.SubprocessError) as error:
            failure = str(error) or type(error).__name__
        out.seek(0)
        err.seek(0)
        stdout, stderr = out.read(), err.read()
    try:
        decoded = stdout.decode("utf-8")
    except UnicodeDecodeError:
        failure = failure or "Native presenter output is not UTF-8"
        decoded = stdout.decode("utf-8", errors="replace")
    return {"stdout": decoded, "stderr": stderr.decode("utf-8", errors="replace"),
            "stdout_hex": stdout.hex(), "stderr_hex": stderr.hex(), "exit_code": exit_code, "error": failure}


def run_case(records, helper, case):
    proposal = proposal_for(case)
    expected, _ = CASES[case]
    record = {"case": case, "proposal": asdict(proposal), "proposal_sha256": proposal_digest(proposal),
              "expected": expected}
    records.append(record)
    record.update(present(helper, proposal, case))
    try:
        require(not record["error"], record["error"])
        record["outcome"] = verify_presenter(proposal, record["stdout"], record["exit_code"])
        require(record["outcome"] == expected, f"Expected {expected}, observed {record['outcome']}")
    except RuntimeError as error:
        record["error"] = str(error)
        raise
    return record


def probe_paths(runner_path, evidence_dir):
    runner = runner_path.resolve(strict=True)
    source = runner.with_name("host_review_macos.swift")
    output = evidence_dir.resolve(strict=True)
    require(output.is_dir() and output.name == ".pi", "Expected the checkout's existing .pi evidence directory")
    require(source.resolve(strict=True) == source and source.is_file(), "Expected a local Swift source file")
    require(not runner.is_relative_to(output.parent) and not source.is_relative_to(output.parent),
            "Run a reviewed private source copy outside the evidence checkout and all active Pi mounts")
    return runner, source, output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", choices=CASES,
                        help="Run just this test case; repeat to select more. Default: all cases.")
    parser.add_argument("--context", choices=("standalone", "plain", "managed"), default="standalone",
                        help="Operator-declared context; the probe does not inspect or control the Pi session.")
    parser.add_argument("--evidence-dir", type=Path, default=Path.cwd() / ".pi",
                        help="Existing checkout .pi directory for inert diagnostic export after the test.")
    args = parser.parse_args()
    try:
        require(sys.platform == "darwin", "Run the native Mac dialog probe on the Mac host, not inside Pi")
        require(sys.stdin.isatty() and sys.stdout.isatty(), "A human-operated host terminal is required")
        compiler = Path("/usr/bin/swiftc")
        require(compiler.is_file() and os.access(compiler, os.X_OK), "macOS Swift compiler unavailable")
        runner, source, output_dir = probe_paths(Path(__file__), args.evidence_dir)
        source_bytes = source.read_bytes()
        require(input("Is this a reviewed host-owned copy outside every active Pi mount? [yes/no] ").strip().lower() == "yes",
                "Trusted source-copy prerequisite not confirmed")
    except (OSError, RuntimeError, KeyboardInterrupt, EOFError) as error:
        print(f"Native dialog probe incomplete: {error}", file=sys.stderr)
        return 1

    cases = [case for case in CASES if not args.case or case in args.case]
    evidence = {"platform": platform.platform(), "context_declared_by_operator": args.context,
                "source_sha256": hashlib.sha256(source_bytes).hexdigest(),
                "runner_sha256": hashlib.sha256(runner.read_bytes()).hexdigest(),
                "source_copy": str(runner.parent), "export_directory": str(output_dir),
                "operator_confirmed_source": True, "cases_requested": cases,
                "cases": [], "operator_confirmed": False, "completed": False}
    try:
        # The helper lives outside the project mount and accepts only inert display text on stdin.
        with tempfile.TemporaryDirectory(prefix="pithos-host-dialog-", dir=Path.home()) as temp:
            scratch = Path(temp).resolve()
            helper = scratch / "review-probe"
            private_source = scratch / source.name
            private_source.write_bytes(source_bytes)
            subprocess.run([str(compiler), "-parse-as-library", str(private_source), "-o", str(helper)],
                           check=True, timeout=180)
            evidence["helper_sha256"] = hashlib.sha256(helper.read_bytes()).hexdigest()
            print("Synthetic native review test. No Git operation or commit will be performed.\n"
                  "Follow the instruction printed before each window. Do not interact with Pi's terminal.", flush=True)
            for case in cases:
                _, instruction = CASES[case]
                print(f"\n{case}: {instruction}", flush=True)
                record = run_case(evidence["cases"], helper, case)
                print(f"Observed {record['outcome']}", flush=True)
        prompt = ("Did the selected native windows appear outside Pi, display the expected review fields "
                  "(including the full long list/message when inspected), perform each requested action, "
                  "and disappear afterward?")
        if args.context != "standalone":
            prompt += " Did the existing Pi terminal remain usable?"
        evidence["operator_confirmed"] = input(prompt + " [yes/no] ").strip().lower() == "yes"
        require(evidence["operator_confirmed"], "Operator did not confirm the native review observations")
        evidence["completed"] = True
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt, EOFError) as error:
        evidence["error"] = str(error) or type(error).__name__
        print(f"Native dialog probe incomplete: {evidence['error']}", file=sys.stderr)

    # Export diagnostics only after the helper exits; the mounted copy is not a consent channel.
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", prefix="host-dialog-evidence-", suffix=".json",
                                     dir=output_dir, delete=False) as report:
        json.dump(evidence, report, indent=2, ensure_ascii=False)
        report.write("\n")
    print(f"Evidence: {report.name}. No commit authority; manual UI viability only.")
    return 0 if evidence["completed"] else 1


if __name__ == "__main__":
    sys.exit(main())
