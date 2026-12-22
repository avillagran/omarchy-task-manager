"""Tests for App Parking ("Aparcar / Shelve") + Persistent Shelf + Rust/Python parity."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bin"))
import task_manager_light as tm

RUST_BIN = ROOT / "bin" / "task-manager-rs" / "target" / "release" / "task-manager"
PY_BIN = ROOT / "bin" / "task-manager-light.sh"


class ShelfUnitTests(unittest.TestCase):
    def test_sanitize_argv_strips_secret_flags(self):
        raw = [
            "my-app",
            "--profile",
            "work",
            "--api-key=secret123",
            "--token",
            "ghp_abc",
            "--password=hunter2",
            "--restore-last-session",
        ]
        self.assertEqual(
            tm.shelf_sanitize_argv(raw),
            ["my-app", "--profile", "work", "--restore-last-session"],
        )

    def test_parse_desktop_exec_handles_env_quotes_and_codes(self):
        line = 'env GTK_THEME=Adwaita /usr/bin/google-chrome-stable --new-window "My Profile" %U'
        self.assertEqual(
            tm.shelf_parse_desktop_exec(line),
            ["/usr/bin/google-chrome-stable", "--new-window", "My Profile"],
        )

    def test_desktop_id_from_systemd_unit(self):
        self.assertEqual(
            tm.shelf_desktop_id_from_unit("app-com.google.Chrome-2740.scope"),
            "com.google.Chrome.desktop",
        )
        self.assertEqual(
            tm.shelf_desktop_id_from_unit("app-gnome-org.gnome.Nautilus-99.scope"),
            "org.gnome.Nautilus.desktop",
        )
        self.assertIsNone(tm.shelf_desktop_id_from_unit("session.slice"))

    def test_classify_app_adapters(self):
        self.assertEqual(tm.shelf_classify_app("google-chrome", "chrome", "")[:2], ("chromium", "high"))
        self.assertEqual(tm.shelf_classify_app("com.mitchellh.ghostty", "ghostty", "")[:2], ("terminal", "partial"))
        self.assertEqual(tm.shelf_classify_app("obsidian", "obsidian", "")[:2], ("editor", "high"))
        self.assertEqual(tm.shelf_classify_app("unknown-bin", "unknown", "")[:2], ("generic", "low"))

    def test_i18n_has_all_shelf_keys_across_5_languages(self):
        data = json.loads((ROOT / "i18n.json").read_text(encoding="utf-8"))
        self.assertEqual(set(data.keys()), {"en", "es", "pt", "fr", "de"})
        base = set(data["en"].keys())
        for lang, entries in data.items():
            self.assertEqual(set(entries.keys()), base, f"mismatch in {lang}")
        for required in ("parkBtnHint", "parkSessionHint", "shelfTitle", "shelfGhostMode", "parkMsgTray"):
            self.assertIn(required, base)


class ShelfCliParityTests(unittest.TestCase):
    def _run(self, cmd, env):
        res = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=15)
        self.assertEqual(res.returncode, 0, f"cmd={cmd} stderr={res.stderr}")
        return json.loads(res.stdout)

    def test_rust_and_python_shelf_cli_parity(self):
        if not RUST_BIN.exists():
            self.skipTest("Rust release binary not built")
        with tempfile.TemporaryDirectory() as tmp:
            os.chmod(tmp, 0o700)
            env = dict(os.environ)
            env["XDG_STATE_HOME"] = tmp

            py_empty = self._run([str(PY_BIN), "shelf"], env)
            rs_empty = self._run([str(RUST_BIN), "shelf"], env)
            self.assertEqual(py_empty, {"entries": [], "total_ram_mb": 0, "total_gpu_mb": 0})
            self.assertEqual(rs_empty, py_empty)

            # Seed one entry in the isolated state dir and test cross-engine read + ghost + drop
            st_dir = Path(tmp) / "omarchy-task-manager"
            st_dir.mkdir(mode=0o700, exist_ok=True)
            sample = {
                "v": 1,
                "entries": [{
                    "id": "sh_chrome_999",
                    "app": "chrome",
                    "title": "Docs",
                    "class": "google-chrome",
                    "desktop_id": "google-chrome.desktop",
                    "argv": ["google-chrome-stable", "--restore-last-session"],
                    "cwd": "/tmp",
                    "adapter": "chromium",
                    "fidelity": "high",
                    "workspace": 2,
                    "workspace_name": "2",
                    "monitor": "eDP-1",
                    "floating": False,
                    "fullscreen": 0,
                    "at": [10, 44],
                    "size": [1400, 900],
                    "freed_ram_mb": 1420,
                    "freed_gpu_mb": 280,
                    "parked_at": 1797500000,
                    "ghost": False,
                    "tray_alive": False,
                    "tray_pid": 0,
                    "note": "Restores browser windows & tabs",
                }],
            }
            (st_dir / "shelf.json").write_text(json.dumps(sample), encoding="utf-8")
            os.chmod(st_dir / "shelf.json", 0o600)

            rs_read = self._run([str(RUST_BIN), "shelf"], env)
            py_read = self._run([str(PY_BIN), "shelf"], env)
            self.assertEqual(rs_read, py_read)
            self.assertEqual(rs_read["total_ram_mb"], 1420)
            self.assertEqual(rs_read["total_gpu_mb"], 280)

            # Toggle ghost via Rust, verify via Python
            g1 = self._run([str(RUST_BIN), "shelf-ghost", "sh_chrome_999", "1"], env)
            self.assertTrue(g1["ok"] and g1["ghost"])
            py_after = self._run([str(PY_BIN), "shelf"], env)
            self.assertTrue(py_after["entries"][0]["ghost"])

            # Verify park-quit <entry_id> works cleanly even if tray_pid already exited
            pq_rs = self._run([str(RUST_BIN), "park-quit", "sh_chrome_999"], env)
            self.assertTrue(pq_rs["ok"] and pq_rs["status"] == "parked")
            pq_py = self._run([str(PY_BIN), "park-quit", "sh_chrome_999"], env)
            self.assertTrue(pq_py["ok"] and pq_py["status"] == "parked")

            # Drop via Python, verify empty via Rust
            dr = self._run([str(PY_BIN), "shelf-drop", "sh_chrome_999"], env)
            self.assertTrue(dr["ok"])
            rs_final = self._run([str(RUST_BIN), "shelf"], env)
            self.assertEqual(rs_final["entries"], [])


if __name__ == "__main__":
    unittest.main()
