"""Offline checks of the inert native-dialog qualification runner."""
import json
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock, patch

import host_review as review


class HostReviewTests(unittest.TestCase):
    def events(self, proposal, outcome="approved"):
        return "\n".join(json.dumps(event) for event in (
            {"event": "ready", "displayed": review.display_text(proposal)},
            {"event": "outcome", "outcome": outcome},
        )) + "\n"

    def test_display_contains_complete_exact_proposal_and_long_message(self):
        proposal = review.proposal_for("approve")
        displayed = review.display_text(proposal)
        for value in (proposal.checkout, proposal.branch, proposal.parent, proposal.tree, proposal.message):
            self.assertIn(value, displayed)
        for status, path in proposal.files:
            self.assertIn(f"{status} {json.dumps(path, ensure_ascii=False)}", displayed)
        self.assertGreater(len(proposal.message), 2000)
        self.assertLessEqual(len(proposal.message), 4096)
        self.assertIn("END OF MESSAGE", displayed)
        self.assertEqual(review.verify_presenter(proposal, self.events(proposal), 0), "approved")

    def test_evidence_identity_changes_for_every_review_field(self):
        proposal = review.proposal_for("approve")
        changes = {
            "checkout": proposal.checkout + "-other", "branch": "refs/heads/other",
            "parent": "3" * 40, "tree": "4" * 40,
            "message": proposal.message + "changed", "files": proposal.files[:-1],
        }
        for name, value in changes.items():
            with self.subTest(name=name):
                changed = replace(proposal, **{name: value})
                self.assertNotEqual(review.proposal_digest(proposal), review.proposal_digest(changed))
                with self.assertRaises(RuntimeError):
                    review.verify_presenter(changed, self.events(proposal), 0)

    def test_nonaffirmative_and_invalid_results_cannot_be_approval_evidence(self):
        proposal = review.proposal_for("decline")
        valid = self.events(proposal)
        for outcome in ("declined", "closed", "cancelled"):
            self.assertEqual(review.verify_presenter(proposal, self.events(proposal, outcome), 0), outcome)
        for output, status in ((valid, 1), ("", 0), (valid + valid, 0),
                               (valid.splitlines()[0], 0), (self.events(proposal, "yes"), 0)):
            with self.subTest(output=output[:40], status=status):
                with self.assertRaises(RuntimeError):
                    review.verify_presenter(proposal, output, status)

    def test_duplicate_json_members_are_refused_even_if_last_value_matches(self):
        proposal = review.proposal_for("approve")
        ready = self.events(proposal).splitlines()[0]
        for output in (ready + '\n{"event":"outcome","outcome":"declined","outcome":"approved"}\n',
                       ready.replace('"displayed": ', '"displayed": "different", "displayed": ', 1)
                       + '\n{"event":"outcome","outcome":"approved"}\n'):
            with self.assertRaises(RuntimeError):
                review.verify_presenter(proposal, output, 0)

    def test_failed_presenter_keeps_attempt_and_raw_diagnostics(self):
        for failure in ("invalid-utf8", "interrupted"):
            with self.subTest(failure=failure):
                records = []
                raw = b"partial presenter output\xff" if failure == "invalid-utf8" else b"partial ready event\n"

                def run(*args, stdout, stderr, **kwargs):
                    stdout.write(raw)
                    stderr.write(b"fixture diagnostic\n")
                    if failure == "interrupted":
                        raise KeyboardInterrupt()
                    return Mock(returncode=0)

                with patch.object(review.subprocess, "run", side_effect=run):
                    with self.assertRaises(RuntimeError):
                        review.run_case(records, Path("/unused"), "approve")
                self.assertEqual(len(records), 1)
                record = records[0]
                self.assertEqual(record["case"], "approve")
                self.assertEqual(bytes.fromhex(record["stdout_hex"]), raw)
                self.assertIn("fixture diagnostic", record["stderr"])
                self.assertNotIn("outcome", record)
                self.assertTrue(record["error"])

    def test_requires_reviewed_source_copy_outside_evidence_checkout(self):
        with tempfile.TemporaryDirectory(prefix="pithos-review-paths-") as temp:
            root = Path(temp).resolve()
            project = root / "workspace"
            evidence = project / ".pi"
            evidence.mkdir(parents=True)
            private = root / "private-copy"
            private.mkdir()
            for directory in (project, private):
                (directory / "host_review.py").write_text("# inert fixture\n")
                (directory / "host_review_macos.swift").write_text("// inert fixture\n")
            with self.assertRaisesRegex(RuntimeError, "outside"):
                review.probe_paths(project / "host_review.py", evidence)
            runner, source, output = review.probe_paths(private / "host_review.py", evidence)
            self.assertEqual((runner.parent, source.parent, output), (private, private, evidence))

    def test_timeout_is_only_evidence_of_timeout_after_ready_not_approval(self):
        proposal = review.proposal_for("timeout")
        ready = self.events(proposal).splitlines()[0] + "\n"
        self.assertEqual(review.verify_presenter(proposal, ready, None), "timeout")
        for output in ("", self.events(proposal)):
            with self.assertRaises(RuntimeError):
                review.verify_presenter(proposal, output, None)


if __name__ == "__main__":
    unittest.main()
