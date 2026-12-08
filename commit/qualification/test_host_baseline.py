"""Offline checks for the opt-in host acceptance runner. All repositories are disposable."""
import io
import os
from pathlib import Path
import subprocess
import socket
import tempfile
import unittest
from unittest.mock import Mock, patch

import host_baseline as baseline


def git(cwd, *args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_OPTIONAL_LOCKS="0")
    return subprocess.check_output(["git", *args], cwd=cwd, env=env).decode()


class HostBaselineTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-baseline-test-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()

    def test_fixture_has_independent_clone_and_two_partially_staged_worktrees(self):
        fixture = baseline.prepare(self.root)
        checkouts = (fixture.primary, fixture.ordinary, *fixture.linked)
        self.assertEqual(len({checkout.path.name for checkout in checkouts}), 4)
        self.assertEqual(fixture.ordinary.git_dir, fixture.ordinary.common_dir)
        self.assertNotEqual(fixture.ordinary.common_dir, fixture.primary.common_dir)
        self.assertEqual([git(c.path, "branch", "--show-current").strip()
                          for c in fixture.linked], ["feature-a", "feature-b"])
        for checkout in fixture.linked:
            self.assertTrue(checkout.path.joinpath(".git").is_file())
            self.assertEqual(checkout.common_dir, fixture.primary.common_dir)
            self.assertNotEqual(checkout.git_dir, checkout.common_dir)
        for checkout in (fixture.ordinary, *fixture.linked):
            with self.subTest(checkout=checkout.path.name):
                self.assertEqual(git(checkout.path, "diff", "--cached", "--name-only"), "plain.txt\n")
                self.assertIn("approved first line", git(checkout.path, "show", ":plain.txt"))
                self.assertNotIn("unstaged last line", git(checkout.path, "show", ":plain.txt"))
                self.assertIn("unstaged last line", checkout.path.joinpath("plain.txt").read_text())
                self.assertIn("unrelated.txt", git(checkout.path, "diff", "--name-only"))
                self.assertEqual(git(checkout.path, "ls-files", "--others", "--exclude-standard"), "scratch.txt\n")
        self.assertEqual(git(fixture.primary.path, "status", "--short"), "")
        for repo in (fixture.ordinary, *fixture.linked):
            self.assertEqual((repo.path / ".pi/extensions/wt-baseline.ts").read_bytes(),
                             Path(baseline.__file__).with_name("observer.ts").read_bytes())
            config = (repo.path / ".pithos").read_text()
            self.assertIn('toolchains: {}\n', config)
            self.assertIn('"@pithos-kit/guild": "npm:0.17.0"', config)

    def test_launcher_generated_outputs_do_not_count_as_unrelated_changes(self):
        repo = baseline.prepare(self.root).ordinary
        before = baseline.snapshot(repo)
        generated = repo.path / ".pithos.d"
        generated.mkdir()
        (generated / "Dockerfile").write_text("fixture Dockerfile\n")
        (generated / "extensions.list").write_text("fixture manifest\n")
        baseline.verify_decline(before, baseline.snapshot(repo))
        (repo.path / "unexpected.txt").write_text("unexpected non-runtime data\n")
        with self.assertRaises(RuntimeError):
            baseline.verify_decline(before, baseline.snapshot(repo))

    def test_unrelated_file_inventory_is_independent_of_repository_ignore_rules(self):
        repo = baseline.prepare(self.root).ordinary
        exclude = repo.git_dir / "info/exclude"
        exclude.parent.mkdir(exist_ok=True)
        exclude.write_text("notes/\n")
        before = baseline.snapshot(repo)
        notes = repo.path / "notes"
        notes.mkdir()
        (notes / "extra.txt").write_text("unexpected extra notes\n")
        after = baseline.snapshot(repo)
        self.assertEqual(before["status"], after["status"])
        self.assertIn("notes/extra.txt", after["files"])
        with self.assertRaisesRegex(RuntimeError, "files"):
            baseline.verify_decline(before, after)

    def test_fixture_status_is_independent_of_host_ignore_and_attributes(self):
        config_home = tempfile.TemporaryDirectory(prefix="pithos-baseline-xdg-")
        self.addCleanup(config_home.cleanup)
        config = Path(config_home.name) / "git"
        config.mkdir()
        (config / "ignore").write_text("scratch.txt\n")
        (config / "attributes").write_text("plain.txt -diff\n")
        with patch.dict(os.environ, {"XDG_CONFIG_HOME": config_home.name}):
            repo = baseline.prepare(self.root).ordinary
            state = baseline.snapshot(repo)
        self.assertIn("?? scratch.txt\n", state["status"])
        self.assertIn("approved first line", state["cached_diff"])

    def test_unexpected_ordinary_registration_is_refused_before_host_git(self):
        repo = baseline.prepare(self.root).ordinary
        (repo.git_dir / "commondir").write_text("unexpected fixture registration\n")
        with patch.object(baseline, "git") as host_git:
            with self.assertRaisesRegex(RuntimeError, "registration"):
                baseline.snapshot(repo)
            host_git.assert_not_called()

    def test_host_git_is_bound_to_validated_fixture_metadata_and_absolute_tools(self):
        repo = baseline.prepare(self.root).linked[0]
        head = git(repo.path, "rev-parse", "HEAD").strip()
        with patch.object(baseline.subprocess, "run", wraps=subprocess.run) as runner:
            self.assertEqual(baseline.fixture_git(repo, "rev-parse", "HEAD").strip(), head)
        args = runner.call_args.args[0]
        env = runner.call_args.kwargs["env"]
        self.assertTrue(Path(args[0]).is_absolute())
        self.assertTrue(all(Path(part).is_absolute() for part in env["PATH"].split(os.pathsep)))
        self.assertEqual(env["GIT_DIR"], str(repo.git_dir))
        self.assertEqual(env["GIT_COMMON_DIR"], str(repo.common_dir))
        self.assertEqual(env["GIT_WORK_TREE"], str(repo.path))
        self.assertEqual(env["GIT_INDEX_FILE"], str(repo.git_dir / "index"))

    def test_host_fixture_git_disables_hook_execution_without_changing_repo_config(self):
        repo = baseline.prepare(self.root).ordinary
        self.assertEqual(baseline.git(repo.path, "config", "--get", "core.hooksPath").strip(), os.devnull)
        self.assertEqual((repo.common_dir / "config").read_bytes(), repo.config)

    def test_capture_records_partial_staging_without_writing_linked_metadata(self):
        fixture = baseline.prepare(self.root)
        repo = fixture.linked[0]
        metadata = {p.relative_to(repo.common_dir): p.read_bytes()
                    for p in repo.common_dir.rglob("*") if p.is_file()}
        before = baseline.snapshot(repo)
        after = baseline.snapshot(repo)
        self.assertEqual(before, after)
        self.assertEqual(before["branch"], "refs/heads/feature-a")
        self.assertEqual(bytes.fromhex(before["index"]), (repo.git_dir / "index").read_bytes())
        self.assertIn("approved first line", before["cached_diff"])
        self.assertIn("unstaged last line", before["diff"])
        self.assertIn("scratch.txt", before["files"])
        self.assertEqual(metadata, {p.relative_to(repo.common_dir): p.read_bytes()
                                    for p in repo.common_dir.rglob("*") if p.is_file()})

    def test_commit_verification_requires_exact_child_tree_message_hooks_and_remaining_edits(self):
        repo = baseline.prepare(self.root).ordinary
        expected_tree = git(repo.path, "write-tree").strip()
        before = baseline.snapshot(repo)
        message = "test: accept partial fixture\n\nPreserve the remaining work."
        # Synthetic verifier exercise, not human/host qualification.
        git(repo.path, "commit", "--cleanup=verbatim", "-m", message)
        after = baseline.snapshot(repo)
        baseline.verify_commit(before, after, expected_tree, message)
        self.assertEqual(bytes.fromhex(after["hook_log"]), b"pre-commit\ncommit-msg\n")
        self.assertEqual(bytes.fromhex(after["hook_message"]).decode(), message + "\n")
        self.assertEqual(after["diff"], before["diff"])
        for field, value in [("head", before["head"]), ("branch", "refs/heads/other"),
                             ("commit", after["commit"].replace(message, "different message")),
                             ("commit", after["commit"].replace(expected_tree, "0" * 40)),
                             ("files", {}), ("cached_diff", "remaining staged work"),
                             ("hook_log", ""), ("staged", "different staged entries")]:
            with self.subTest(field=field):
                with self.assertRaises(RuntimeError):
                    baseline.verify_commit(before, {**after, field: value}, expected_tree, message)
        changed_hooks = {**after["metadata"], "hooks/pre-commit": [0o755, "changed"]}
        with self.assertRaisesRegex(RuntimeError, "hooks"):
            baseline.verify_commit(before, {**after, "metadata": changed_hooks}, expected_tree, message)
        # The managed launch reuses the ordinary fixture and must keep the first hunk's unstaged remainder.
        second_tree = baseline.stage_partial(repo, "managed.txt")
        second_before = baseline.snapshot(repo)
        second_message = "test: accept second partial fixture"
        git(repo.path, "commit", "--cleanup=verbatim", "-m", second_message)
        second_after = baseline.snapshot(repo)
        baseline.verify_commit(second_before, second_after, second_tree, second_message)
        self.assertIn("unstaged last line", repo.path.joinpath("plain.txt").read_text())
        self.assertIn("plain.txt", second_after["diff"])

    def test_decline_preserves_staging_and_distinguishes_raw_index_refresh(self):
        repo = baseline.prepare(self.root).ordinary
        before = baseline.snapshot(repo)
        self.assertTrue(baseline.verify_decline(before, baseline.snapshot(repo)))
        # A raw-byte change is recorded separately from staged entries/flags.
        self.assertFalse(baseline.verify_decline(before, {**before, "index": "00"}))
        git(repo.path, "add", "plain.txt")
        with self.assertRaisesRegex(RuntimeError, "staged"):
            baseline.verify_decline(before, baseline.snapshot(repo))

    def test_linked_verification_detects_changes_in_the_other_worktree_index(self):
        fixture = baseline.prepare(self.root)
        first, second = fixture.linked
        before = baseline.snapshot(first)
        baseline.verify_linked(before, baseline.snapshot(first))
        git(second.path, "add", "plain.txt")
        with self.assertRaisesRegex(RuntimeError, "metadata"):
            baseline.verify_linked(before, baseline.snapshot(first))

    def test_refuses_inspection_after_fixture_git_configuration_or_registration_changed(self):
        fixture = baseline.prepare(self.root)
        git(fixture.ordinary.path, "config", "user.name", "Changed fixture identity")
        with self.assertRaisesRegex(RuntimeError, "configuration changed"):
            baseline.snapshot(fixture.ordinary)
        first, second = fixture.linked
        (first.path / ".git").write_bytes((second.path / ".git").read_bytes())
        with self.assertRaisesRegex(RuntimeError, "registration changed"):
            baseline.snapshot(first)

    def report(self, repo, label="normal", managed=False):
        linked = bool(repo.registration)
        return {
            "kind": "snapshot", "label": label, "cwd": str(repo.path), "mode": "tui", "hasUI": True,
            "pi": "1.6.0", "runtime": "node test", "packages": baseline.MIGRATED_PACKAGES,
            "planState": "active" if label in ("plan", "plan-reload") else "inactive",
            "companionCommands": [{"name": command, "path": f"/home/pi/.pi/agent/npm/node_modules/@pithos-kit/{name}/extensions/index.ts"}
                                  for name, command in (("guild", "guild"), ("atlas", "pithos"), ("plan", "plan"), ("telos", "tasks"))],
            "commands": [{"name": "commit", "path": "/opt/pithos-commit/index.ts"},
                         {"name": "skill:conventional-commit", "path": "/opt/pithos-commit/skills/conventional-commit/SKILL.md"}],
            "tools": [{"name": "create_commit", "path": "/opt/pithos-commit/index.ts"}],
            "active": ["read", "create_commit", "guild_handover", "pithos_info", "telos_tasks"] + (["pithos_app_status"] if managed else []),
            "status": {"code": 128 if linked else 0, "stdout": "" if linked else baseline.snapshot(repo)["status"],
                       "stderr": "fatal: not a git repository" if linked else ""},
            "metadata": {"code": 128 if linked else 0, "stdout": "" if linked else f"{repo.git_dir}\n{repo.common_dir}\n"},
            "mounts": ["/", str(repo.path)], "pointer": repo.registration[0][1].decode() if linked else None,
            "pointerVisible": False,
        }

    def test_historical_cohort_is_separate_and_has_only_legacy_pins(self):
        fixture = baseline.prepare(self.root, legacy=True)
        repo = fixture.ordinary
        config = (repo.path / ".pithos").read_text()
        for name, version in baseline.LEGACY_PACKAGES.items():
            self.assertIn(f'"@pithos-kit/{name}": "npm:{version}"', config)
        report = self.report(repo)
        owner = "/home/pi/.pi/agent/npm/node_modules/@pithos-kit/guild"
        extension = owner + "/extensions/index.ts"
        report.update(packages=baseline.LEGACY_PACKAGES,
                      commands=[{"name": "commit", "path": extension},
                                {"name": "skill:conventional-commit", "path": owner + "/skills/conventional-commit/SKILL.md"}],
                      tools=[{"name": "create_commit", "path": extension}])
        status = baseline.snapshot(repo)["status"]
        baseline.verify_snapshots(repo, [report], ["normal"], legacy=True, managed=False, status=status)
        with self.assertRaises(RuntimeError):
            baseline.verify_snapshots(repo, [report], ["normal"], legacy=False, managed=False, status=status)

    def test_incompatible_home_identity_refuses_before_creating_fixture(self):
        with patch.object(baseline.sys, "argv", ["host_baseline.py", "--pithos", baseline.GIT_EXECUTABLE]), \
             patch.object(baseline.sys.stdin, "isatty", return_value=True), \
             patch.object(baseline.sys.stdout, "isatty", return_value=True), \
             patch.dict(os.environ, {"PITHOS_REPO": ""}), \
             patch.object(baseline.shutil, "which", return_value=baseline.GIT_EXECUTABLE), \
             patch.object(baseline.os, "geteuid", return_value=501), \
             patch.object(baseline.os, "getegid", return_value=1000), \
             patch.object(baseline, "select_docker", side_effect=RuntimeError("Unexpected Docker selection")) as select, \
             patch.object(baseline.tempfile, "mkdtemp") as make_fixture, \
             patch.object(baseline.sys, "stderr", new_callable=io.StringIO) as stderr:
            self.assertEqual(baseline.main(), 1)
            self.assertIn("501:20", stderr.getvalue())
        select.assert_not_called()
        make_fixture.assert_not_called()

    def test_docker_selection_pins_the_same_local_socket_for_launcher_and_observations(self):
        endpoint = self.root / "docker.sock"
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(endpoint))
            env = {"DOCKER_HOST": f"unix://{endpoint}"}
            with patch.object(baseline.shutil, "which", return_value=baseline.GIT_EXECUTABLE), \
                 patch.object(baseline, "docker_query", return_value="fixture-daemon linux test") as query:
                connection = baseline.select_docker(env)
                self.assertEqual(connection.environment["DOCKER_HOST"], f"unix://{endpoint}")
                connection.recheck()
                self.assertEqual(query.call_args.args[1]["DOCKER_HOST"], connection.environment["DOCKER_HOST"])
                query.return_value = "different-daemon linux test"
                with self.assertRaisesRegex(RuntimeError, "Docker daemon changed"):
                    connection.recheck()
        for env in ({"DOCKER_CONTEXT": "default"}, {"DOCKER_HOST": "tcp://localhost:2375"}):
            with patch.object(baseline.shutil, "which", return_value=baseline.GIT_EXECUTABLE), \
                 patch.object(baseline, "docker_query") as query:
                with self.assertRaises(RuntimeError):
                    baseline.select_docker(env)
                query.assert_not_called()

    def test_unsettled_container_preserves_exit_evidence_without_post_launch_report_reads(self):
        fixture = baseline.prepare(self.root)
        connection = Mock(environment={})
        with patch.object(baseline, "ensure_settled", side_effect=[None, None, RuntimeError("still running")]), \
             patch.object(baseline, "report_entries", return_value=[]) as reports, \
             patch.object(baseline.subprocess, "run", return_value=Mock(returncode=0)), \
             patch("builtins.input", return_value=""):
            with self.assertRaisesRegex(RuntimeError, "still running"):
                baseline.launch(fixture, Path("/unused"), fixture.ordinary, "plain", "fixture", "instructions", connection)
        reports.assert_called_once()
        self.assertTrue((self.root / "evidence/fixture-exit.json").is_file())
        self.assertFalse((self.root / "evidence/fixture-runtime.json").exists())

    def test_selected_managed_approval_uses_existing_partial_hunk_without_other_launches(self):
        fixture = baseline.prepare(self.root)
        calls = []

        def launch(fixture, executable, repo, mode, label, instructions, connection):
            calls.append(label)
            self.assertIn("already staged hunk of plain.txt", instructions)
            self.assertNotIn("/plan", instructions)
            self.assertEqual(git(repo.path, "diff", "--cached", "--name-only"), "plain.txt\n")
            snapshot = self.report(repo, managed=True)
            message = "test: qualify managed local commit\n\nPreserve the remaining fixture changes."
            git(repo.path, "commit", "--cleanup=verbatim", "-m", message)
            return 0, [{"kind": "session-start", "reason": "startup"}, snapshot,
                       {"kind": "commit-result", "message": message, "noVerify": False, "isError": False,
                        "details": {"committed": True, "hash": git(repo.path, "rev-parse", "HEAD").strip()}}]

        with patch.object(baseline, "launch", side_effect=launch), patch.object(baseline, "ensure_settled"), \
             patch.object(baseline, "attest"):
            baseline.run_selected(fixture, Path("/unused"), None, ["managed-approve"])
        self.assertEqual(calls, ["managed-approve"])
        self.assertTrue((self.root / "evidence/managed-approve-verified.json").is_file())
        self.assertFalse((self.root / "evidence/plain-decline-before.json").exists())

    def test_selected_plan_only_requires_reload_but_no_commit_result(self):
        fixture = baseline.prepare(self.root)
        entries = [{"kind": "session-start", "reason": "startup"}]
        for label in ("normal", "plan", "plan-reload", "restored"):
            if label == "plan-reload":
                entries.append({"kind": "session-start", "reason": "reload"})
            report = self.report(fixture.ordinary, label, managed=True)
            if label in ("plan", "plan-reload"):
                report["active"] = ["read", "update_plan_draft"]
            entries.append(report)
        with patch.object(baseline, "launch", return_value=(0, entries)) as launch, \
             patch.object(baseline, "ensure_settled"), patch.object(baseline, "attest"):
            baseline.run_selected(fixture, Path("/unused"), None, ["managed-plan"])
        launch.assert_called_once()
        self.assertNotIn("already staged hunk", launch.call_args.args[5])
        self.assertTrue((self.root / "evidence/managed-plan-verified.json").is_file())

    def test_selected_steps_route_in_order_and_use_second_hunk_after_plain_approval(self):
        fixture = baseline.prepare(self.root)
        with patch.object(baseline, "run_ordinary") as ordinary, patch.object(baseline, "run_linked") as linked:
            baseline.run_selected(fixture, Path("/unused"), None,
                                  ["managed-api-b", "managed-approve", "plain-approve"])
        self.assertEqual([call.args[2:] for call in ordinary.call_args_list],
                         [("plain", None, ["approve"], "plain.txt"),
                          ("managed", None, ["approve"], "managed.txt")])
        self.assertEqual([call.args[2:] for call in linked.call_args_list],
                         [("plain", None, []), ("managed", None, ["api-b"])])

    def test_successful_launcher_exit_without_observations_keeps_baseline_incomplete(self):
        fixture = baseline.prepare(self.root)
        with patch.object(baseline, "launch", return_value=(0, [])), patch.object(baseline, "ensure_settled"):
            with self.assertRaisesRegex(RuntimeError, "session startup"):
                baseline.run_ordinary(fixture, Path("/unused"), "plain", None, ["decline"], "plain.txt")
        self.assertTrue((self.root / "evidence/plain-decline-before.json").is_file())
        self.assertTrue((self.root / "evidence/plain-decline-after.json").is_file())
        self.assertFalse((self.root / "evidence/completed.json").exists())

    def test_runtime_reports_require_the_real_mount_and_single_correct_owner(self):
        repo = baseline.prepare(self.root).ordinary
        report = self.report(repo)
        status = baseline.snapshot(repo)["status"]
        baseline.verify_snapshots(repo, [report], ["normal"], legacy=False, managed=False, status=status)
        for patch in [{"mounts": ["/"]}, {"packages": baseline.LEGACY_PACKAGES}, {"hasUI": False},
                      {"commands": report["commands"] + [{"name": "commit:2", "path": "/different"}]},
                      {"active": ["read"]}, {"companionCommands": []}, {"planState": "active"}]:
            with self.subTest(patch=patch):
                with self.assertRaises(RuntimeError):
                    baseline.verify_snapshots(repo, [{**report, **patch}], ["normal"], legacy=False,
                                              managed=False, status=status)

    def test_runtime_sequence_requires_actual_reload_and_commit_after_plan_restoration(self):
        startup = {"kind": "session-start", "reason": "startup"}
        reload = {"kind": "session-start", "reason": "reload"}
        labels = ["normal", "plan", "plan-reload", "restored"]
        snapshots = [{"kind": "snapshot", "label": label} for label in labels]
        result = {"kind": "commit-result"}
        entries = [startup, *snapshots[:2], reload, *snapshots[2:], result]
        baseline.verify_sequence(entries, labels, commit_attempt=True)
        for invalid in ([startup, *snapshots, result], [*entries[:-2], result, snapshots[-1]],
                        [*entries, result], snapshots):
            with self.assertRaises(RuntimeError):
                baseline.verify_sequence(invalid, labels, commit_attempt=True)

    def test_tool_outcome_requires_one_controlled_commit_attempt(self):
        message = "test: fixture\n\nExact body."
        event = {"kind": "commit-result", "message": message, "noVerify": False,
                 "isError": False, "details": {"committed": False, "reason": "cancelled"}}
        baseline.verify_result([event], message, approved=False)
        for entries in ([], [event, event], [{**event, "noVerify": True}],
                        [{**event, "message": "wrong"}], [{**event, "details": {"committed": False}}]):
            with self.subTest(entries=entries):
                with self.assertRaises(RuntimeError):
                    baseline.verify_result(entries, message, approved=False)
        baseline.verify_result([{**event, "details": {"committed": True, "hash": "abc"}}],
                               message, approved=True, commit="abc")
        with self.assertRaises(RuntimeError):
            baseline.verify_result([{**event, "details": {"committed": True, "hash": "other"}}],
                                   message, approved=True, commit="abc")

    def test_plan_snapshot_must_remove_commit_tool_and_linked_metadata_must_be_absent(self):
        fixture = baseline.prepare(self.root)
        repo = fixture.ordinary
        status = baseline.snapshot(repo)["status"]
        report = self.report(repo, label="plan", managed=True)
        with self.assertRaisesRegex(RuntimeError, "Plan"):
            baseline.verify_snapshots(repo, [report], ["plan"], legacy=False, managed=True, status=status)
        with self.assertRaisesRegex(RuntimeError, "Plan"):
            baseline.verify_snapshots(repo, [{**report, "active": ["read"]}], ["plan"],
                                      legacy=False, managed=True, status=status)
        baseline.verify_snapshots(repo, [{**report, "active": ["read", "update_plan_draft"]}], ["plan"],
                                  legacy=False, managed=True, status=status)
        linked = fixture.linked[0]
        report = self.report(linked, label="linked", managed=True)
        baseline.verify_snapshots(linked, [report], ["linked"], legacy=False, managed=True, status="")
        with self.assertRaisesRegex(RuntimeError, "external metadata"):
            baseline.verify_snapshots(linked, [{**report, "mounts": [*report["mounts"], str(fixture.root)]}],
                                      ["linked"], legacy=False, managed=True, status="")


if __name__ == "__main__":
    unittest.main()
