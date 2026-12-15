import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OS_SETUP = ROOT / "bin" / "task-manager-os-setup.sh"


def run_status(env_extra: dict) -> dict:
    env = os.environ.copy()
    env.update(env_extra)
    proc = subprocess.run(
        [str(OS_SETUP), "status"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(proc.stdout.strip())


class TestOsSetup(unittest.TestCase):
    def test_status_only_tracks_upstream_merged_dropins(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            xdg.mkdir()
            sys_root = root / "sysroot"
            sys_root.mkdir()
            limits = root / "limits"
            limits.write_text(
                "Limit                     Soft Limit           Hard Limit           Units\n"
                "Max nice priority         0                    0                    \n",
                encoding="utf-8",
            )

            st = run_status(
                {
                    "XDG_CONFIG_HOME": str(xdg),
                    "TM_OS_SYS_ROOT": str(sys_root),
                    "TM_OS_PROC_LIMITS": str(limits),
                }
            )
            self.assertEqual(st["cpu"], "missing")
            self.assertEqual(st["nice"], "missing")
            self.assertEqual(st["missing_count"], 2)
            self.assertEqual(st["tm_installed_count"], 0)
            self.assertEqual(st["legacy_count"], 0)
            self.assertFalse(st["needs_reboot"])
            # Retired patches must never appear in status JSON
            for retired in ("io", "zram", "thp", "mglru"):
                self.assertNotIn(retired, st)

    def test_status_detects_legacy_retired_files_without_marking_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            (xdg / "systemd" / "user" / "app-.scope.d").mkdir(parents=True)
            (xdg / "systemd" / "user" / "app-.scope.d" / "10-omarchy-tm-cpu.conf").write_text(
                "[Scope]\nCPUWeight=100\n", encoding="utf-8"
            )
            (xdg / "systemd" / "user" / "app-.scope.d" / "20-omarchy-tm-io.conf").write_text(
                "[Scope]\nIOAccounting=yes\n", encoding="utf-8"
            )
            sys_root = root / "sysroot"
            (sys_root / "etc" / "systemd" / "system" / "user@.service.d").mkdir(parents=True)
            (sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "26-omarchy-tm-io.conf").write_text(
                "[Service]\nDelegate=io\n", encoding="utf-8"
            )
            (sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-tm-nice.conf").write_text(
                "[Service]\nLimitNICE=20\n", encoding="utf-8"
            )
            (sys_root / "etc" / "tmpfiles.d").mkdir(parents=True)
            (sys_root / "etc" / "tmpfiles.d" / "99-omarchy-tm-mglru.conf").write_text(
                "w- /sys/kernel/mm/lru_gen/enabled - - - - y\n", encoding="utf-8"
            )
            limits = root / "limits"
            limits.write_text(
                "Max nice priority         0                    0                    \n",
                encoding="utf-8",
            )

            st = run_status(
                {
                    "XDG_CONFIG_HOME": str(xdg),
                    "TM_OS_SYS_ROOT": str(sys_root),
                    "TM_OS_PROC_LIMITS": str(limits),
                }
            )
            self.assertEqual(st["cpu"], "active")
            self.assertEqual(st["nice"], "installed")
            self.assertEqual(st["missing_count"], 0)
            self.assertEqual(st["legacy_count"], 3)
            self.assertEqual(st["tm_installed_count"], 5)
            self.assertTrue(st["needs_reboot"])

    def test_status_detects_upstream_merged_cpu_and_nice_dropins(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            xdg.mkdir()
            sys_root = root / "sysroot"
            (sys_root / "etc" / "systemd" / "user" / "app-.scope.d").mkdir(parents=True)
            (sys_root / "etc" / "systemd" / "user" / "app-.scope.d" / "10-omarchy.conf").write_text(
                "[Scope]\nCPUWeight=100\n", encoding="utf-8"
            )
            (sys_root / "usr" / "lib" / "systemd" / "system" / "user@.service.d").mkdir(parents=True)
            (sys_root / "usr" / "lib" / "systemd" / "system" / "user@.service.d" / "28-omarchy-nice.conf").write_text(
                "[Service]\nLimitNICE=20\n", encoding="utf-8"
            )
            limits = root / "limits"
            limits.write_text(
                "Max nice priority         20                   20                   \n",
                encoding="utf-8",
            )

            st = run_status(
                {
                    "XDG_CONFIG_HOME": str(xdg),
                    "TM_OS_SYS_ROOT": str(sys_root),
                    "TM_OS_PROC_LIMITS": str(limits),
                }
            )
            self.assertEqual(st["cpu"], "active")
            self.assertEqual(st["nice"], "active")
            self.assertEqual(st["missing_count"], 0)
            self.assertEqual(st["legacy_count"], 0)
            self.assertEqual(st["tm_installed_count"], 0)
            self.assertFalse(st["needs_reboot"])

    def test_retired_upstream_patches_cannot_be_applied(self):
        src = OS_SETUP.read_text(encoding="utf-8")
        # Permanent regression guard: discarded upstream PRs (#22833, #22832, #22929)
        # and MGLRU boot forcing must never reappear in task-manager-os-setup.sh.
        for forbidden in (
            "Delegate=io",
            "IOAccounting=yes",
            "lzo-rle zstd",
            "transparent_hugepage",
            "lru_gen/enabled",
        ):
            self.assertNotIn(forbidden, src)


if __name__ == "__main__":
    unittest.main()
