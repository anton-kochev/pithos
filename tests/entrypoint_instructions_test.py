"""Run the real startup script with container paths redirected to isolated fixtures."""
import fcntl
import json
import os
import pathlib
import stat
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
NAME = "pithos-instructions.ts"


def gnu_mv():
    """entrypoint.sh runs in the Linux image and needs GNU `mv -T`; BSD mv lacks it."""
    with tempfile.TemporaryDirectory() as temp:
        source = pathlib.Path(temp) / "source"
        source.touch()
        return subprocess.run(["mv", "-fT", "--", str(source), str(source) + ".moved"],
                              capture_output=True).returncode == 0


@unittest.skipUnless(gnu_mv(), "entrypoint.sh needs GNU mv -T (Linux image); host mv is BSD")
class EntrypointStartupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        self.agent = self.root / "agent"
        self.defaults = self.root / "defaults"
        (self.defaults / "extensions").mkdir(parents=True)
        self.bundled = self.defaults / "extensions" / NAME
        self.bundled.write_text("current bundled instructions\n")
        self.target = self.agent / "extensions" / NAME
        script = (ROOT / "entrypoint.sh").read_text()
        self.llm_dummy = self.root / "llm-auth.json"
        for old, new in [("/home/pi/.pi/agent", self.agent),
                         ("/opt/pi-defaults", self.defaults),
                         ("/etc/pithos/extensions.list", self.root / "absent-manifest"),
                         ("/home/pi/.config/gh", self.root / "gh"),
                         ("/home/pi/.git-credentials", self.root / "git-credentials"),
                         ("/run/pithos-llm/auth.json", self.llm_dummy)]:
            script = script.replace(old, str(new))
        self.script = self.root / "entrypoint.sh"
        self.script.write_text(script)

    def start(self, **env):
        return subprocess.run(
            ["bash", str(self.script), "bash", "-c", "printf startup-complete"],
            env={**os.environ, "GIT_USER_NAME": "", "GIT_USER_EMAIL": "",
                 "PITHOS_GITHUB_STATUS": "", "PITHOS_LLM_STATUS": "", **env},
            capture_output=True, text=True)

    def old_tokens(self):
        (self.root / "gh").mkdir(exist_ok=True)
        hosts = self.root / "gh" / "hosts.yml"
        credentials = self.root / "git-credentials"
        for path in (hosts, credentials):
            path.write_text("secret\n")
        return hosts, credentials

    def test_a_ready_github_broker_retires_old_tokens(self):
        hosts, credentials = self.old_tokens()
        result = self.start(PITHOS_GITHUB_STATUS="ready")
        self.assert_started(result)
        self.assertFalse(hosts.exists())
        self.assertFalse(credentials.exists())
        self.assertIn("Revoke them on GitHub", result.stderr)
        self.assert_started(self.start(PITHOS_GITHUB_STATUS="ready"))

    def test_old_tokens_stay_without_the_broker(self):
        hosts, credentials = self.old_tokens()
        for status in ("", "unconfigured", "unavailable"):
            result = self.start(PITHOS_GITHUB_STATUS=status)
            self.assert_started(result)
            self.assertNotIn("Revoke", result.stderr)
        self.assertTrue(hosts.exists())
        self.assertTrue(credentials.exists())

    def assert_started(self, result):
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "startup-complete")

    def test_saved_pi_preferences_survive_the_next_start(self):
        self.assert_started(self.start())
        path = self.agent / "settings.json"
        saved = json.loads(path.read_text())
        self.assertEqual(saved["tuiMode"], "regular")
        saved.update(tuiMode="fullscreen", theme="dark", defaultProvider="anthropic",
                     enabledModels=["anthropic/*"])
        saved["terminal"]["showTerminalProgress"] = False
        saved["retry"]["maxRetries"] = 0
        path.write_text(json.dumps(saved))

        self.assert_started(self.start())
        self.assertEqual(json.loads(path.read_text()), saved)

    def test_new_settings_leave_timeouts_to_pi(self):
        self.assert_started(self.start())
        settings = json.loads((self.agent / "settings.json").read_text())
        self.assertNotIn("httpIdleTimeoutMs", settings)
        self.assertNotIn("timeoutMs", settings["retry"]["provider"])

    def test_existing_file_only_gets_the_provider_retry_limit(self):
        self.agent.mkdir()
        path = self.agent / "settings.json"
        path.write_text("{}")

        self.assert_started(self.start())
        self.assertEqual(json.loads(path.read_text()), {
            "retry": {"provider": {"maxRetries": 0}},
        })

    def test_existing_migration_preserves_custom_retry_settings(self):
        self.agent.mkdir()
        path = self.agent / "settings.json"
        for override in [{"timeoutMs": 120000}, {"timeoutMs": 600000}, {"maxRetries": 2}]:
            with self.subTest(override=override):
                saved = {
                    "theme": "dark", "httpIdleTimeoutMs": 450000,
                    "retry": {"maxRetries": 0, "provider": override},
                }
                path.write_text(json.dumps(saved))

                self.assert_started(self.start())
                saved["retry"]["provider"] = {"maxRetries": 0, **override}
                self.assertEqual(json.loads(path.read_text()), saved)

    def test_invalid_settings_warn_without_replacing_the_file(self):
        self.agent.mkdir()
        path = self.agent / "settings.json"
        for content in ["", "{broken", "[]", "{} {}"]:
            with self.subTest(content=content):
                path.write_text(content)
                result = self.start()
                self.assert_started(result)
                self.assertIn("warning", result.stderr)
                self.assertEqual(path.read_text(), content)

    def test_clearing_preferences_does_not_trigger_a_settings_rewrite(self):
        self.assert_started(self.start())
        path = self.agent / "settings.json"
        saved = json.loads(path.read_text())
        del saved["tuiMode"], saved["terminal"]["clearOnShrink"]
        saved["modelThinkingLevels"].popitem()
        after_clear = json.dumps(saved)
        path.write_text(after_clear)

        self.assert_started(self.start())
        self.assertEqual(path.read_text(), after_clear)

        # Pi removes the whole key when the user clears the last override.
        del saved["modelThinkingLevels"]
        path.write_text(json.dumps(saved))
        self.assert_started(self.start())
        self.assertNotIn("modelThinkingLevels", json.loads(path.read_text()))

    def test_stale_instructions_refresh_without_clobbering_user_files(self):
        self.target.parent.mkdir(parents=True)
        self.target.write_text("stale instructions\n")
        user = self.target.parent / "user.ts"
        user.write_text("user extension\n")
        config = self.agent / "custom.json"
        config.write_text('{"user": true}\n')
        (self.defaults / "extensions" / "user.ts").write_text("default extension\n")
        (self.defaults / "custom.json").write_text("{}\n")
        self.assert_started(self.start())
        self.assertEqual(self.target.read_text(), self.bundled.read_text())
        self.assertEqual(user.read_text(), "user extension\n")
        self.assertEqual(config.read_text(), '{"user": true}\n')

    def test_fresh_and_repeat_startup_use_current_bundle(self):
        self.assert_started(self.start())
        self.assertEqual(self.target.read_text(), self.bundled.read_text())
        self.assert_started(self.start())
        self.bundled.write_text("next image instructions\n")
        self.assert_started(self.start())
        self.assertEqual(self.target.read_text(), "next image instructions\n")
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_file_symlinks_are_replaced_without_writing_their_targets(self):
        for kind in ["file", "directory", "missing"]:
            with self.subTest(kind=kind):
                outside = self.root / kind
                if kind == "file":
                    outside.write_text("user content\n")
                elif kind == "directory":
                    outside.mkdir()
                self.target.parent.mkdir(parents=True, exist_ok=True)
                self.target.unlink(missing_ok=True)
                self.target.symlink_to(outside, target_is_directory=kind == "directory")
                self.assert_started(self.start())
                self.assertFalse(self.target.is_symlink())
                self.assertEqual(self.target.read_text(), self.bundled.read_text())
                if kind == "file":
                    self.assertEqual(outside.read_text(), "user content\n")
                elif kind == "directory":
                    self.assertEqual(list(outside.iterdir()), [])
                else:
                    self.assertFalse(outside.exists())
                self.target.unlink()

    def test_missing_bundle_fails_visibly_and_preserves_stale_file(self):
        self.target.parent.mkdir(parents=True)
        self.target.write_text("stale instructions\n")
        self.bundled.unlink()
        result = self.start()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to refresh managed pithos-instructions.ts", result.stderr)
        self.assertNotIn("startup-complete", result.stdout)
        self.assertEqual(self.target.read_text(), "stale instructions\n")
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_destination_directory_is_not_used_as_a_copy_target(self):
        self.target.mkdir(parents=True)
        result = self.start()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to refresh managed pithos-instructions.ts", result.stderr)
        self.assertNotIn("startup-complete", result.stdout)
        self.assertEqual(list(self.target.iterdir()), [])
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_symlinked_extensions_directory_fails_without_touching_user_directory(self):
        outside = self.root / "user-extensions"
        outside.mkdir()
        sentinel = outside / NAME
        sentinel.write_text("user-owned instructions\n")
        self.agent.mkdir()
        self.target.parent.symlink_to(outside, target_is_directory=True)
        result = self.start()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pithos-instructions.ts", result.stderr)
        self.assertNotIn("startup-complete", result.stdout)
        self.assertEqual(sentinel.read_text(), "user-owned instructions\n")
        self.assertEqual(list(outside.iterdir()), [sentinel])

    def test_settings_rewrite_is_atomic_preserves_mode_and_leaves_no_temp_files(self):
        self.agent.mkdir()
        path = self.agent / "settings.json"
        path.write_text("{}")
        path.chmod(0o600)

        self.assert_started(self.start())
        self.assertEqual(json.loads(path.read_text()), {
            "retry": {"provider": {"maxRetries": 0}},
        })
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        leftovers = [p.name for p in self.agent.iterdir() if p.name.startswith(".settings.json.")]
        self.assertEqual(leftovers, [])

    def test_startup_lock_serializes_concurrent_runs_and_releases_before_exec(self):
        self.agent.mkdir()
        (self.agent / "settings.json").write_text("{}")
        lock_path = self.agent / ".pithos-entrypoint.lock"

        # Hold the lock externally: entrypoint must wait until released.
        with open(lock_path, "w") as lock_handle:
            fcntl.flock(lock_handle.fileno(), fcntl.LOCK_EX)
            proc = subprocess.Popen(
                ["bash", str(self.script), "bash", "-c",
                 # Once exec'd, the child command must be able to acquire the
                 # lock non-blocking — proving entrypoint released it before exec.
                 f"flock -n {lock_path} true && printf startup-complete"],
                env={**os.environ, "GIT_USER_NAME": "", "GIT_USER_EMAIL": ""},
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            time.sleep(0.25)
            self.assertIsNone(proc.poll(), "entrypoint should block while lock is held")
            fcntl.flock(lock_handle.fileno(), fcntl.LOCK_UN)

        stdout, stderr = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 0, stderr)
        self.assertEqual(stdout, "startup-complete")
        self.assertIn(
            "pithos: waiting for another pithos startup on this project...",
            stderr,
        )

        # Hammer with 6 parallel startups against a fresh agent dir.
        self.agent.joinpath("settings.json").unlink()
        procs = [
            subprocess.Popen(
                ["bash", str(self.script), "bash", "-c", "printf startup-complete"],
                env={**os.environ, "GIT_USER_NAME": "", "GIT_USER_EMAIL": ""},
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            for _ in range(6)
        ]
        for p in procs:
            out, err = p.communicate(timeout=15)
            self.assertEqual(p.returncode, 0, err)
            self.assertEqual(out, "startup-complete")
        saved = json.loads((self.agent / "settings.json").read_text())
        self.assertEqual(saved["retry"]["provider"]["maxRetries"], 0)
        leftovers = [p.name for p in self.agent.iterdir() if p.name.startswith(".settings.json.")]
        self.assertEqual(leftovers, [])

    def test_symlinked_startup_lock_is_refused(self):
        outside = self.root / "outside-target"
        outside.write_text("keep-me\n")
        self.agent.mkdir()
        (self.agent / ".pithos-entrypoint.lock").symlink_to(outside)
        result = self.start()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refusing symlinked startup lock", result.stderr)
        self.assertEqual(outside.read_text(), "keep-me\n")

    def write_llm_dummies(self):
        dummies = {
            "openai": {
                "type": "oauth",
                "access": "pithos-broker-openai",
                "refresh": "pithos-broker",
                "expires": 4102444800000,
                "clientId": "pithos-broker",
                "scopes": ["chatgpt.tokens.use.direct"],
            },
            "google-ai-ultra": {
                "type": "oauth",
                "access": "pithos-broker-google-ai-ultra",
                "refresh": "pithos-broker",
                "expires": 4102444800000,
            },
        }
        self.llm_dummy.write_text(json.dumps(dummies))
        return dummies

    def test_ready_llm_broker_retires_brokered_providers_and_preserves_others(self):
        dummies = self.write_llm_dummies()
        self.agent.mkdir()
        auth_path = self.agent / "auth.json"
        auth_path.write_text(json.dumps({
            "openai": {
                "type": "oauth",
                "access": "REAL_OPENAI_SECRET",
                "refresh": "REAL_OPENAI_REFRESH",
                "expires": 1800000000000,
                "clientId": "cid",
            },
            "google-ai-ultra": {
                "type": "oauth",
                "access": "REAL_GOOGLE_SECRET",
                "refresh": "REAL_GOOGLE_REFRESH",
                "expires": 1800000000000,
                "dpopKey": {"kty": "EC", "crv": "P-256", "x": "a", "y": "b", "d": "REAL_DPOP_D"},
            },
            "anthropic": {
                "type": "api_key",
                "key": "unbrokered-stays",
            },
        }))
        oauth_path = self.agent / "oauth.json"
        oauth_path.write_text(json.dumps({"openai": {"refresh": "LEGACY_SECRET"}}))

        result = self.start(PITHOS_LLM_STATUS="ready")
        self.assert_started(result)
        self.assertIn("google-ai-ultra, openai", result.stderr)
        self.assertIn("Revoke them on the provider", result.stderr)
        for secret in ("REAL_OPENAI_SECRET", "REAL_GOOGLE_SECRET", "REAL_DPOP_D", "LEGACY_SECRET"):
            self.assertNotIn(secret, result.stderr)
            self.assertNotIn(secret, auth_path.read_text())

        merged = json.loads(auth_path.read_text())
        self.assertEqual(merged["openai"], dummies["openai"])
        self.assertEqual(merged["google-ai-ultra"], dummies["google-ai-ultra"])
        self.assertEqual(merged["anthropic"], {"type": "api_key", "key": "unbrokered-stays"})
        self.assertEqual(stat.S_IMODE(auth_path.stat().st_mode), 0o600)
        self.assertFalse(oauth_path.exists())

        # Second run with placeholders already installed is quiet and idempotent.
        again = self.start(PITHOS_LLM_STATUS="ready")
        self.assert_started(again)
        self.assertNotIn("Revoke", again.stderr)

    def test_anthropic_api_key_is_swapped_for_placeholder_and_warned_about_when_off(self):
        placeholder = {"anthropic": {"type": "api_key", "key": "pithos-broker-anthropic"}}
        self.llm_dummy.write_text(json.dumps(placeholder))
        self.agent.mkdir()
        auth_path = self.agent / "auth.json"
        for real in (
            {"type": "api_key", "key": "REAL_ANTHROPIC_KEY"},
            {"type": "oauth", "access": "REAL_MAX_ACCESS", "refresh": "REAL_MAX_REFRESH", "expires": 1},
        ):
            auth_path.write_text(json.dumps({"anthropic": real}))
            result = self.start(PITHOS_LLM_STATUS="ready")
            self.assert_started(result)
            self.assertIn("removed old LLM tokens from this project's volume (anthropic)", result.stderr)
            self.assertNotIn("REAL_", result.stderr)
            self.assertEqual(json.loads(auth_path.read_text()), placeholder)

        again = self.start(PITHOS_LLM_STATUS="ready")
        self.assert_started(again)
        self.assertNotIn("Revoke", again.stderr)

        off = self.start(PITHOS_LLM_STATUS="unconfigured")
        self.assert_started(off)
        self.assertIn("broker placeholders (anthropic)", off.stderr)

    def test_llm_auth_is_untouched_without_ready_broker(self):
        self.write_llm_dummies()
        self.agent.mkdir()
        auth_path = self.agent / "auth.json"
        original = json.dumps({"openai": {"type": "oauth", "access": "keep", "refresh": "keep", "expires": 1}})
        auth_path.write_text(original)
        for status in ("", "unconfigured", "unavailable"):
            result = self.start(PITHOS_LLM_STATUS=status)
            self.assert_started(result)
            self.assertNotIn("Revoke", result.stderr)
            self.assertNotIn("placeholders", result.stderr)
        self.assertEqual(auth_path.read_text(), original)

    def test_stale_llm_placeholders_warn_when_broker_is_off(self):
        dummies = self.write_llm_dummies()
        self.agent.mkdir()
        (self.agent / "auth.json").write_text(json.dumps(dummies))
        for status in ("", "unconfigured", "unavailable"):
            result = self.start(PITHOS_LLM_STATUS=status)
            self.assert_started(result)
            self.assertIn("google-ai-ultra, openai", result.stderr)
            self.assertIn("Run /login inside Pi", result.stderr)
            self.assertIn("pithos auth import", result.stderr)


if __name__ == "__main__":
    unittest.main()
