import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PY_BIN = ROOT / "bin" / "task-manager-light.sh"
RS_BIN = ROOT / "bin" / "task-manager-rs" / "target" / "debug" / "task-manager"

sys.path.insert(0, str(ROOT / "bin"))
import task_manager_light as tm


class TestLiveParkParity(unittest.TestCase):
    def test_id_and_special_validation(self):
        self.assertTrue(tm.park_valid_id("pk_chrome_2802_123456"))
        self.assertFalse(tm.park_valid_id(""))
        self.assertFalse(tm.park_valid_id("../bad"))
        self.assertFalse(tm.park_valid_id("bad;id"))
        self.assertTrue(tm._park_valid_special("special:tm-parked-pk_chrome_1-0"))
        self.assertFalse(tm._park_valid_special("special:minimized"))
        self.assertFalse(tm._park_valid_special("special:tm-parked-a;b"))

    def test_pref_validation_park_relaunch_mode(self):
        self.assertEqual(tm.pref_value("park_relaunch", "restore"), "restore")
        self.assertEqual(tm.pref_value("park_relaunch", "ask"), "ask")
        self.assertIsNone(tm.pref_value("park_relaunch", "kill"))

    def test_validate_entry_rejects_bad_thumb_outside_runtime_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.chmod(tmp, 0o700)
            old_rt = os.environ.get("XDG_RUNTIME_DIR")
            os.environ["XDG_RUNTIME_DIR"] = tmp
            try:
                raw = {
                    "id": "pk_chrome_1_000001",
                    "app": "chrome",
                    "pid": 100,
                    "start": 10,
                    "windows": [
                        {
                            "address": "0x1234abcd",
                            "special_ws": "special:tm-parked-pk_chrome_1_000001-0",
                            "ws": 2,
                            "thumb": "/etc/passwd",
                        }
                    ],
                }
                v = tm._park_validate_entry(raw)
                self.assertIsNotNone(v)
                self.assertEqual(v["thumb"], "")
                self.assertEqual(v["windows"][0]["thumb"], "")
            finally:
                if old_rt is None:
                    os.environ.pop("XDG_RUNTIME_DIR", None)
                else:
                    os.environ["XDG_RUNTIME_DIR"] = old_rt

    def test_cli_parity_python_and_rust_empty_parked(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.chmod(tmp, 0o700)
            env = {**os.environ, "XDG_RUNTIME_DIR": tmp, "XDG_STATE_HOME": tmp}
            env.pop("HYPRLAND_INSTANCE_SIGNATURE", None)

            py_out = subprocess.check_output(
                [str(PY_BIN), "parked"], env=env, text=True, timeout=10
            ).strip()
            self.assertEqual(json.loads(py_out), [])

            py_u = subprocess.check_output(
                [str(PY_BIN), "unpark", "pk_missing_1"], env=env, text=True, timeout=10
            ).strip()
            self.assertEqual(json.loads(py_u)["status"], "not_found")

            if RS_BIN.exists():
                rs_out = subprocess.check_output(
                    [str(RS_BIN), "parked"], env=env, text=True, timeout=10
                ).strip()
                self.assertEqual(json.loads(rs_out), [])

                rs_u = subprocess.check_output(
                    [str(RS_BIN), "unpark", "pk_missing_1"], env=env, text=True, timeout=10
                ).strip()
                self.assertEqual(json.loads(rs_u)["status"], "not_found")


if __name__ == "__main__":
    unittest.main()
