"""Offline checks for the host-only Docker probe. These do not launch Docker."""
from copy import deepcopy
import json
from unittest.mock import Mock, patch
from pathlib import Path
import tempfile
import unittest

import host_baseline as base
import selected_staging as selected
import private_docker as probe
from private_docker_guest import measure


class PrivateDockerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-view-test-")
        self.addCleanup(temp.cleanup)
        self.fixture = base.prepare(Path(temp.name))
        self.target, self.sibling = self.fixture.linked
        self.seed = selected.materialize(self.fixture, selected.pin(self.fixture, 0))

    def test_create_connection_has_empty_private_cli_config_and_same_daemon(self):
        env = {"DOCKER_HOST": "unix:///fixture.sock", "DOCKER_CONFIG": "/operator/config"}
        original = base.DockerConnection(Path("/unused"), Path("/fixture.sock"), (1, 2), (3, 4), "id linux 1", env)
        private = probe.isolate_cli_config(original, self.fixture)
        config = Path(private.environment["DOCKER_CONFIG"])
        self.assertEqual(config.parent, self.fixture.root)
        self.assertEqual(list(config.iterdir()), [])
        self.assertEqual(private.daemon, original.daemon)
        self.assertEqual(private.environment["DOCKER_HOST"], original.environment["DOCKER_HOST"])
        self.assertEqual(original.environment["DOCKER_CONFIG"], "/operator/config")

    def test_guest_private_stage_matches_independent_host_reference_without_source_metadata(self):
        control = selected.materialize(self.fixture, selected.pin(self.fixture, 0))
        expected = probe.reference(control)
        before = base.snapshot(self.target)
        seed = base.snapshot(self.seed)
        hidden = self.fixture.root / "hidden-common"
        self.target.common_dir.rename(hidden)
        try:
            with tempfile.TemporaryDirectory(dir=self.fixture.root) as scratch:
                observed = measure(self.target.path, self.seed.git_dir, Path(scratch), base.GIT_EXECUTABLE)
            self.assertEqual(observed, expected)
            self.assertNotEqual(observed["before"]["tree"], observed["after"]["tree"])
            self.assertEqual(base.snapshot(self.seed), seed)
        finally:
            hidden.rename(self.target.common_dir)
        self.assertEqual(base.snapshot(self.target), before)

    def inspected(self, prefix=""):
        paths = {"/wt-work": self.target.path, "/wt-seed": self.seed.git_dir}
        return {"Id": "b" * 64, "Image": "sha256:" + "a" * 64, "State": {"Status": "created"},
                "Config": {"User": "501:20"}, "Mounts": [
                    {"Type": "bind", "Source": prefix + str(p), "Destination": d, "RW": False} for d, p in paths.items()],
                "HostConfig": {"NetworkMode": "none", "ReadonlyRootfs": True, "Privileged": False,
                               "Tmpfs": {"/wt-private": "rw"}, "Mounts": [
                                   {"Type": "bind", "Source": prefix + str(p), "Target": d, "ReadOnly": True}
                                   for d, p in paths.items()]}}

    def test_desktop_alias_is_only_accepted_on_macos(self):
        c = self.inspected("/host_mnt")
        state = json.dumps({"Status": "exited", "ExitCode": 0, "OOMKilled": False})
        connection = Mock()
        connection.query.side_effect = [c["Id"], json.dumps([c]), '{}', state, c["Id"]]
        with patch.object(probe.sys, "platform", "darwin"):
            probe.launch(connection, self.fixture, self.seed, c["Image"], 501, 20, {})
        self.assertEqual([x.args[0] for x in connection.query.call_args_list], ["create", "inspect", "start", "inspect", "rm"])
        connection = Mock()
        connection.query.side_effect = [c["Id"], json.dumps([c]), c["Id"]]
        with patch.object(probe.sys, "platform", "linux"), self.assertRaisesRegex(RuntimeError, "bind"):
            probe.launch(connection, self.fixture, self.seed, c["Image"], 501, 20, {})
        self.assertEqual([x.args[0] for x in connection.query.call_args_list], ["create", "inspect", "rm"])

    def test_unexpected_resolved_mount_is_refused_before_guest_starts(self):
        c = self.inspected()
        c["Mounts"].append({"Type": "volume", "Source": "unrelated", "Destination": "/unexpected", "RW": True})
        def reply(*args):
            if args[0] == "inspect":
                return json.dumps([c])
            if args[0] in ("create", "rm"):
                return c["Id"]
            self.fail("started guest with unexpected resolved mount")
        connection = Mock()
        connection.query.side_effect = reply
        with self.assertRaisesRegex(RuntimeError, "bind"):
            probe.launch(connection, self.fixture, self.seed, c["Image"], 501, 20, {})
        self.assertEqual([x.args[0] for x in connection.query.call_args_list], ["create", "inspect", "rm"])

    def test_extra_mount_is_refused_before_start_and_only_created_container_is_removed(self):
        image = "sha256:" + "a" * 64
        cid = "b" * 64
        calls = []

        class Connection:
            def recheck(self):
                pass

            def query(_, *args):
                calls.append(args)
                if args[0] == "create":
                    return cid
                if args[0] == "inspect":
                    return json.dumps([{"Id": cid, "Image": image, "State": {"Status": "created"},
                                        "HostConfig": {"Mounts": [{"Type": "bind", "Source": str(path), "Target": dest,
                                                                   "ReadOnly": True} for path, dest in (
                                            (self.target.path, "/wt-work"), (self.seed.git_dir, "/wt-seed"),
                                            (self.target.common_dir, "/unexpected"))]}}])
                self.assertEqual(args, ("rm", "-f", cid))
                return cid

        with self.assertRaisesRegex(RuntimeError, "bind"):
            probe.launch(Connection(), self.fixture, self.seed, image, 501, 20, {})
        self.assertEqual([a[0] for a in calls], ["create", "inspect", "rm"])

    def test_host_orchestration_rejects_bad_guest_even_after_clean_container_exit(self):
        def wrong_guest(connection, fixture, seed, image, uid, gid, report):
            report["guest"] = {"pointer": self.target.registration[0][1].decode(), "admin_visible": False,
                               "uid": uid, "gid": gid, "git": {}, "mounts": {
                                   "/wt-work": {"mode": "ro"}, "/wt-seed": {"mode": "ro"},
                                   "/wt-private": {"mode": "rw", "type": "tmpfs"}}}
            report["container_removed"] = True
        report = {}
        with patch.object(probe, "launch", side_effect=wrong_guest):
            with self.assertRaisesRegex(RuntimeError, "Git view differs"):
                probe.check(None, self.fixture, "sha256:" + "a" * 64, report)
        self.assertNotEqual(report["expected"]["before"]["tree"], report["expected"]["after"]["tree"])
        self.assertEqual(len(report["before"]), 5)
        self.assertEqual(report["before"], report["after"])
        self.assertNotIn(report["sibling_blob"], report["expected"]["objects"])

    def test_failed_launch_retains_preservation_evidence_only_after_confirmed_removal(self):
        for removed in (True, False):
            with self.subTest(removed=removed), tempfile.TemporaryDirectory() as root:
                fixture = base.prepare(Path(root))
                report = {}
                def failed(*args):
                    if removed:
                        report["container_removed"] = True
                    raise RuntimeError("original fixture launch failure")
                with patch.object(probe, "launch", side_effect=failed):
                    with self.assertRaisesRegex(RuntimeError, "original fixture launch failure"):
                        probe.check(None, fixture, "sha256:" + "a" * 64, report)
                self.assertEqual(report["preservation"], "unchanged" if removed else "unverified")
                self.assertEqual("after" in report, removed)
                if removed:
                    self.assertEqual(report["before"], report["after"])

    def test_guest_must_report_exact_pointer_mount_modes_identity_and_private_view(self):
        expected = {"before": {"tree": "first"}, "after": {"tree": "second"}}
        pointer = self.target.registration[0][1].decode()
        report = {"pointer": pointer, "admin_visible": False, "uid": 501, "gid": 20, "git": expected,
                  "mounts": {"/wt-work": {"mode": "ro", "type": "test-bind"},
                             "/wt-seed": {"mode": "ro", "type": "test-bind"},
                             "/wt-private": {"mode": "rw", "type": "tmpfs"}}}
        probe.verify_guest(report, expected, pointer, 501, 20)
        for path, replacement in ((("pointer",), "gitdir: elsewhere"), (("admin_visible",), True), (("uid",), 0),
                                  (("mounts", "/wt-seed", "mode"), "rw"), (("mounts", "/wt-work", "mode"), "rw"),
                                  (("mounts", "/wt-private", "type"), "ext4"), (("git", "after", "tree"), "first")):
            with self.subTest(path=path):
                changed = deepcopy(report)
                parent = changed
                for key in path[:-1]:
                    parent = parent[key]
                parent[path[-1]] = replacement
                with self.assertRaises(RuntimeError):
                    probe.verify_guest(changed, expected, pointer, 501, 20)

    def test_create_mounts_only_selected_worktree_and_private_seed_readonly(self):
        args = probe.create_args(self.fixture, self.seed, "sha256:" + "a" * 64, 501, 20)
        self.assertEqual(args[0], "create")
        mounts = [args[i+1] for i, a in enumerate(args) if a == "--mount"]
        self.assertCountEqual(mounts, [f"type=bind,src={self.target.path},dst=/wt-work,readonly",
                                       f"type=bind,src={self.seed.git_dir},dst=/wt-seed,readonly"])
        self.assertIn("--read-only", args)
        self.assertIn("--pull=never", args)
        self.assertIn("--network=none", args)
        self.assertIn("--cap-drop=ALL", args)
        self.assertIn("--user=501:20", args)
        self.assertEqual(len([a for a in args if a.startswith("--tmpfs=") and "/wt-private:" in a]), 1)
        with self.assertRaises(RuntimeError):
            probe.create_args(self.fixture, self.target, "sha256:" + "a" * 64, 501, 20)


if __name__ == "__main__":
    unittest.main()
