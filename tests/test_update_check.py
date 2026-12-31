import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock
import urllib.error

REPO = Path(__file__).resolve().parent.parent
HELPER = REPO / "bin" / "task-manager-update-check.py"


def _load_helper():
    spec = importlib.util.spec_from_file_location("task_manager_update_check", HELPER)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeResponse(io.BytesIO):
    def __init__(self, body, headers=None):
        super().__init__(body)
        self.headers = headers or {}

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()
        return False


class UpdateCheckTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = _load_helper()

    def _make_plugin(self, tmp, version="0.7.0"):
        plugin = Path(tmp) / "plugin"
        plugin.mkdir()
        (plugin / "manifest.json").write_text(
            json.dumps({"id": "io.github.avillagran.omarchy-task-manager", "version": version}),
            encoding="utf-8",
        )
        return plugin

    def test_semver_validation(self):
        self.assertEqual(self.mod.parse_semver("0.8.0"), (0, 8, 0))
        self.assertEqual(self.mod.parse_semver("v1.12.3"), (1, 12, 3))
        self.assertLess(self.mod.parse_semver("0.9.9"), self.mod.parse_semver("0.10.0"))
        for bad in ("", None, 123, "0.8", "0.8.0-rc1", "0.8.0; id", "1000.0.0", "a.b.c"):
            self.assertIsNone(self.mod.parse_semver(bad), f"should reject {bad!r}")

    def test_version_files_and_i18n_parity(self):
        manifest = json.loads((REPO / "manifest.json").read_text(encoding="utf-8"))
        cargo_toml = (REPO / "bin/task-manager-rs/Cargo.toml").read_text(encoding="utf-8")
        cargo_lock = (REPO / "bin/task-manager-rs/Cargo.lock").read_text(encoding="utf-8")
        ver = manifest["version"]
        self.assertIsNotNone(self.mod.parse_semver(ver))
        self.assertIn(f'version = "{ver}"', cargo_toml)
        self.assertIn(f'version = "{ver}"', cargo_lock)

        i18n = json.loads((REPO / "i18n.json").read_text(encoding="utf-8"))
        self.assertEqual(set(i18n.keys()), {"en", "es", "pt", "fr", "de"})
        base_keys = set(i18n["en"].keys())
        for lang, table in i18n.items():
            self.assertEqual(set(table.keys()), base_keys, f"mismatch in {lang}")
        for key in ("updateBanner", "updateBtn", "updateNotifyTitle", "updateNotifyBody",
                    "prefsCheckUpdates", "prefsCheckNow", "prefsUpToDate", "prefsUpdateReady"):
            self.assertIn(key, base_keys)

    def test_4h_cache_force_and_notify_once_per_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            plugin = self._make_plugin(tmp, version="0.7.0")
            cache_home = Path(tmp) / "cache"
            env = {"XDG_CACHE_HOME": str(cache_home)}

            with mock.patch.dict(os.environ, env, clear=False), \
                 mock.patch.object(self.mod, "fetch_remote_version",
                                   return_value=("ok", (0, 8, 0), '"etag-1"', "")) as m_fetch, \
                 mock.patch.object(self.mod, "send_desktop_notification", return_value=True) as m_notify:
                t0 = 1_765_000_000
                r1 = self.mod.check_updates(
                    plugin,
                    notify_title="Task Manager v%1 available",
                    notify_body="Installed v%2",
                    now=t0,
                )
                self.assertTrue(r1["update_available"])
                self.assertEqual(r1["current"], "0.7.0")
                self.assertEqual(r1["latest"], "0.8.0")
                self.assertTrue(r1["notified"])
                self.assertFalse(r1["cached"])
                m_fetch.assert_called_once()
                m_notify.assert_called_once_with("Task Manager v0.8.0 available", "Installed v0.7.0")

                # 2 hours later (< 4h): must use cache and NOT hit network or re-notify
                m_fetch.reset_mock()
                m_notify.reset_mock()
                r2 = self.mod.check_updates(
                    plugin,
                    notify_title="Task Manager v%1 available",
                    notify_body="Installed v%2",
                    now=t0 + 7200,
                )
                self.assertTrue(r2["cached"])
                self.assertTrue(r2["update_available"])
                self.assertFalse(r2["notified"])
                m_fetch.assert_not_called()
                m_notify.assert_not_called()

                # --force bypasses 4h cache, sends ETag, handles 304, does NOT re-notify same version
                m_fetch.return_value = ("not_modified", None, '"etag-1"', "")
                r3 = self.mod.check_updates(
                    plugin,
                    force=True,
                    notify_title="Task Manager v%1 available",
                    notify_body="Installed v%2",
                    now=t0 + 7300,
                )
                self.assertFalse(r3["cached"])
                self.assertTrue(r3["update_available"])
                self.assertEqual(r3["latest"], "0.8.0")
                self.assertFalse(r3["notified"])
                m_fetch.assert_called_once_with("0.7.0", etag='"etag-1"')
                m_notify.assert_not_called()

                # 4h+ later with a NEW version 0.9.0: notifies once for 0.9.0
                m_fetch.reset_mock()
                m_fetch.return_value = ("ok", (0, 9, 0), '"etag-2"', "")
                r4 = self.mod.check_updates(
                    plugin,
                    notify_title="Task Manager v%1 available",
                    notify_body="Installed v%2",
                    now=t0 + 7300 + self.mod.CHECK_INTERVAL_SEC + 1,
                )
                self.assertEqual(r4["latest"], "0.9.0")
                self.assertTrue(r4["notified"])
                m_notify.assert_called_once_with("Task Manager v0.9.0 available", "Installed v0.7.0")

    def test_dev_ahead_of_main_never_nags(self):
        with tempfile.TemporaryDirectory() as tmp:
            plugin = self._make_plugin(tmp, version="0.8.0")
            cache_home = Path(tmp) / "cache"
            with mock.patch.dict(os.environ, {"XDG_CACHE_HOME": str(cache_home)}, clear=False), \
                 mock.patch.object(self.mod, "fetch_remote_version",
                                   return_value=("ok", (0, 7, 0), '"e"', "")), \
                 mock.patch.object(self.mod, "send_desktop_notification") as m_notify:
                r = self.mod.check_updates(plugin, notify_title="v%1", notify_body="v%2", now=1_765_000_000)
                self.assertFalse(r["update_available"])
                self.assertFalse(r["notified"])
                m_notify.assert_not_called()

    def test_transient_error_backs_off_15m_without_losing_cached_latest(self):
        with tempfile.TemporaryDirectory() as tmp:
            plugin = self._make_plugin(tmp, version="0.7.0")
            cache_home = Path(tmp) / "cache"
            t0 = 1_765_000_000
            with mock.patch.dict(os.environ, {"XDG_CACHE_HOME": str(cache_home)}, clear=False):
                with mock.patch.object(self.mod, "fetch_remote_version",
                                       return_value=("ok", (0, 8, 0), '"e1"', "")):
                    self.mod.check_updates(plugin, now=t0)

                # After 4h, network fails
                t1 = t0 + self.mod.CHECK_INTERVAL_SEC + 10
                with mock.patch.object(self.mod, "fetch_remote_version",
                                       return_value=("error", None, '"e1"', "offline")):
                    r_err = self.mod.check_updates(plugin, now=t1)
                self.assertEqual(r_err["error"], "offline")
                self.assertTrue(r_err["update_available"])
                self.assertEqual(r_err["latest"], "0.8.0")

                # 5 min later: still inside 15-min backoff, no network call
                with mock.patch.object(self.mod, "fetch_remote_version") as m_fetch:
                    r_wait = self.mod.check_updates(plugin, now=t1 + 300)
                    self.assertTrue(r_wait["cached"])
                    m_fetch.assert_not_called()

                # 16 min later: retries network
                with mock.patch.object(self.mod, "fetch_remote_version",
                                       return_value=("not_modified", None, '"e1"', "")) as m_fetch:
                    r_retry = self.mod.check_updates(plugin, now=t1 + 16 * 60)
                    self.assertFalse(r_retry["cached"])
                    m_fetch.assert_called_once()

    def test_rejects_oversize_and_redirects_and_symlink_cache(self):
        # Oversize response
        big_resp = FakeResponse(b"{" + b" " * (self.mod.MAX_RESPONSE_BYTES + 10) + b"}")
        fake_opener = mock.Mock()
        fake_opener.open.return_value = big_resp
        with mock.patch("urllib.request.build_opener", return_value=fake_opener):
            status, ver, _, err = self.mod.fetch_remote_version("0.7.0")
            self.assertEqual(status, "error")
            self.assertIsNone(ver)
            self.assertIn("too large", err)

        # Redirect refused by _NoRedirect
        handler = self.mod._NoRedirect()
        req = mock.Mock(full_url=self.mod.MANIFEST_URL)
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            handler.redirect_request(req, None, 302, "Found", {}, "https://evil.example/manifest.json")
        ctx.exception.close()

        # Symlinked cache dir rejected
        with tempfile.TemporaryDirectory() as tmp:
            plugin = self._make_plugin(tmp, version="0.7.0")
            cache_home = Path(tmp) / "cache"
            cache_home.mkdir()
            target = Path(tmp) / "real"
            target.mkdir()
            (cache_home / "omarchy-task-manager").symlink_to(target)
            with mock.patch.dict(os.environ, {"XDG_CACHE_HOME": str(cache_home)}, clear=False):
                r = self.mod.check_updates(plugin, now=1_765_000_000)
                self.assertNotEqual(r["error"], "")
                self.assertFalse(r["update_available"])

    def test_qml_format_update_error_prefers_root_cause(self):
        """BarWidget.formatUpdateError must surface git/validate errors above the generic final line."""
        qml = (REPO / "BarWidget.qml").read_text(encoding="utf-8")
        self.assertIn("function formatUpdateError(text)", qml)
        self.assertIn("root.updateError = root.formatUpdateError(text)", qml)
        node = shutil.which("node")
        if not node:
            self.skipTest("node not installed")
        script = (
            "const fs = require('fs'), assert = require('assert');\n"
            "const qml = fs.readFileSync(process.argv[1], 'utf8');\n"
            "const m = qml.match(/function formatUpdateError\\(text\\) \\{[\\s\\S]*?\\n  \\}/);\n"
            "assert(m);\n"
            "const fn = new Function('text', m[0].replace(/^function formatUpdateError\\(text\\) \\{/, '').replace(/\\n  \\}$/, ''));\n"
            "assert.strictEqual(fn('Updating a..b\\nerror: Your local changes would be overwritten\\nomarchy-plugin-update: refusing update'), 'error: Your local changes would be overwritten');\n"
            "assert.strictEqual(fn('omarchy-plugin-validate: symlinks not allowed\\nomarchy-plugin-update: refusing update'), 'omarchy-plugin-validate: symlinks not allowed');\n"
            "assert.strictEqual(fn('omarchy-plugin-update: fetch failed'), 'omarchy-plugin-update: fetch failed');\n"
            "assert.strictEqual(fn(''), '');\n"
        )
        res = subprocess.run([node, "-e", script, str(REPO / "BarWidget.qml")], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)


if __name__ == "__main__":
    unittest.main()
