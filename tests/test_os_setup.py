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
            self.assertEqual(st["io_sched"], "missing")
            self.assertEqual(st["missing_count"], 3)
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
            self.assertEqual(st["io_sched"], "missing")
            self.assertEqual(st["missing_count"], 1)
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
            (sys_root / "etc" / "udev" / "rules.d").mkdir(parents=True)
            (sys_root / "etc" / "udev" / "rules.d" / "60-omarchy-io-scheduler.rules").write_text(
                'ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="sd*", ATTR{queue/rotational}=="0", ATTR{queue/scheduler}="kyber"\n',
                encoding="utf-8",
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
            self.assertEqual(st["io_sched"], "active")
            self.assertEqual(st["missing_count"], 0)
            self.assertEqual(st["legacy_count"], 0)
            self.assertEqual(st["tm_installed_count"], 0)
            self.assertFalse(st["needs_reboot"])

    def test_retired_upstream_patches_cannot_be_applied(self):
        src = OS_SETUP.read_text(encoding="utf-8")
        # Permanent regression guard: discarded upstream PRs (#22833, #22929)
        # and MGLRU boot forcing must never reappear in task-manager-os-setup.sh.
        for forbidden in (
            "Delegate=io",
            "IOAccounting=yes",
            "transparent_hugepage",
            "lru_gen/enabled",
        ):
            self.assertNotIn(forbidden, src)
        # Two-tier zram (#22832, closed upstream) exists only behind its own
        # explicit `zram-apply`: never in the upstream-merged `apply` path.
        apply_block = src[src.index('# === action == "apply" ==='):]
        zram_block = src[src.index('if [[ $action == "zram-apply" ]]'):src.index('if [[ $action == "cleanup" ]]')]
        self.assertNotIn("lzo-rle zstd", apply_block)
        self.assertNotIn("zram", apply_block)
        self.assertEqual(src.count("lzo-rle zstd"), 1)
        self.assertIn("lzo-rle zstd", zram_block)

    def _closed_status(self, zram=None, files=(), recomp="", hypr=None, path_extra=None):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            xdg.mkdir()
            sys_root = root / "sysroot"
            sys_root.mkdir()
            limits = root / "limits"
            limits.write_text("Max nice priority         0                    0                    \n", encoding="utf-8")
            zdir = root / "zram0"
            if zram is not None:
                zdir.mkdir()
                (zdir / "comp_algorithm").write_text(zram + "\n", encoding="utf-8")
                (zdir / "recompress").write_text("", encoding="utf-8")
                (zdir / "recomp_algorithm").write_text(recomp, encoding="utf-8")
            for rel in files:
                f = sys_root / rel
                f.parent.mkdir(parents=True, exist_ok=True)
                f.write_text("x\n", encoding="utf-8")
            if hypr is not None:
                (xdg / "hypr").mkdir()
                for name, text in hypr.items():
                    (xdg / "hypr" / name).write_text(text, encoding="utf-8")
            # No real hyprctl: the X-Ray suggestion comes from a stub.
            tools = root / "tools"
            tools.mkdir()
            env = {
                "XDG_CONFIG_HOME": str(xdg),
                "TM_OS_SYS_ROOT": str(sys_root),
                "TM_OS_PROC_LIMITS": str(limits),
                "TM_OS_ZRAM_SYSFS": str(zdir),
                "PATH": str(tools) + ":/usr/bin:/bin",
            }
            if path_extra:
                for name, body in path_extra.items():
                    t = tools / name
                    t.write_text(body, encoding="utf-8")
                    t.chmod(0o700)
            return run_status(env)

    def test_closed_upstream_zram_tier_state_and_suggestion(self):
        conf = "etc/systemd/zram-generator.conf.d/93-omarchy-tm-zram-tier.conf"
        algos = "[lzo-rle] lzo lz4 lz4hc zstd deflate 842"
        st = self._closed_status(zram=algos)["closed"]["zram_tier"]
        self.assertEqual((st["pr"], st["state"], st["suggest"], st["primary"]), (22832, "missing", True, "lzo-rle"))
        # 8 GiB and below: Omarchy already compresses with zstd, nothing to gain.
        st = self._closed_status(zram="lzo-rle lz4 [zstd]")["closed"]["zram_tier"]
        self.assertEqual((st["state"], st["suggest"], st["primary"]), ("missing", False, "zstd"))
        # No zram0 or a kernel without recompression: not applicable.
        self.assertEqual(self._closed_status()["closed"]["zram_tier"]["state"], "na")
        # Installed, waiting for the reboot that registers zstd...
        full = self._closed_status(zram=algos, files=[conf])
        self.assertEqual(full["closed"]["zram_tier"]["state"], "installed")
        self.assertTrue(full["needs_reboot"])
        self.assertEqual(full["tm_installed_count"], 1)
        # ...and active once it is registered.
        # The kernel lists every algorithm and brackets the chosen one (as on the M2).
        real_recomp = "#1: lzo-rle lzo lz4 lz4hc [zstd] deflate 842\n"
        st = self._closed_status(zram=algos, files=[conf], recomp=real_recomp)["closed"]["zram_tier"]
        self.assertEqual((st["state"], st["suggest"]), ("active", False))
        # zstd merely listed, not selected, is not active.
        st = self._closed_status(zram=algos, files=[conf], recomp="#1: lzo-rle [lz4] zstd\n")["closed"]["zram_tier"]
        self.assertEqual(st["state"], "installed")
        # The retired v0.9.x preview of the same tier: shown as legacy, not offered again.
        legacy = "etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
        st = self._closed_status(zram=algos, files=[legacy], recomp=real_recomp)["closed"]["zram_tier"]
        self.assertEqual((st["state"], st["suggest"]), ("legacy", False))
        # Optional opt-ins never count as missing upstream drop-ins.
        self.assertEqual(full["missing_count"], 3)

    def test_closed_upstream_xray_state_and_suggestion(self):
        st = self._closed_status()["closed"]["xray"]
        self.assertEqual((st["pr"], st["state"], st["suggest"]), (22644, "off", False))
        hyprctl = {"hyprctl": '#!/bin/sh\ncase "$2" in\n  decoration:blur:enabled) echo \'{"option":"x","int": 1}\' ;;\n'
                              '  *) echo \'{"option":"x","int": 0}\' ;;\nesac\n'}
        self.assertTrue(self._closed_status(path_extra=hyprctl)["closed"]["xray"]["suggest"])
        applied = {"task-manager-blur-xray.lua": "-- x\n",
                   "hyprland.lua": 'require("hypr.task-manager-blur-xray")\n'}
        st = self._closed_status(hypr=applied, path_extra=hyprctl)["closed"]["xray"]
        self.assertEqual((st["state"], st["suggest"]), ("on", False))
        # A module file without the require line is not applied.
        st = self._closed_status(hypr={"task-manager-blur-xray.lua": "-- x\n", "hyprland.lua": ""})["closed"]["xray"]
        self.assertEqual(st["state"], "off")

    def test_zram_apply_refuses_where_it_cannot_help_without_sudo(self):
        for zram, code in ((None, 1), ("lzo-rle [zstd]", 0)):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                zdir = root / "zram0"
                if zram:
                    zdir.mkdir()
                    (zdir / "comp_algorithm").write_text(zram, encoding="utf-8")
                    (zdir / "recompress").write_text("", encoding="utf-8")
                    (zdir / "recomp_algorithm").write_text("", encoding="utf-8")
                tools = root / "tools"
                tools.mkdir()
                sudo = tools / "sudo"
                sudo.write_text("#!/bin/sh\necho SUDO >> \"$0.log\"\nexit 1\n", encoding="utf-8")
                sudo.chmod(0o700)
                env = dict(os.environ, TM_OS_SYS_ROOT=str(root / "sys"), TM_OS_ZRAM_SYSFS=str(zdir),
                           XDG_CONFIG_HOME=str(root / "xdg"), PATH=str(tools) + ":/usr/bin:/bin")
                r = subprocess.run([str(OS_SETUP), "zram-apply"], env=env, capture_output=True, text=True,
                                   stdin=subprocess.DEVNULL, timeout=10)
                self.assertEqual(r.returncode, code, r.stdout + r.stderr)
                self.assertFalse((tools / "sudo.log").exists())
                self.assertFalse((root / "sys").exists())

    def test_suspend_and_restore_roundtrip_preserves_upstream_and_restores_all_tm_patches(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            sys_root = root / "sysroot"
            user_stash = root / "user-stash"
            # Upstream Omarchy file (must NEVER be touched by suspend/restore)
            up_nice = sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-nice.conf"
            up_nice.parent.mkdir(parents=True)
            up_nice.write_text("[Service]\nLimitNICE=20\n", encoding="utf-8")

            # Task Manager patches: user +cpu, root +nice, legacy zram, and zram-tier
            tm_cpu = xdg / "systemd" / "user" / "app-.scope.d" / "10-omarchy-tm-cpu.conf"
            tm_cpu.parent.mkdir(parents=True)
            tm_cpu.write_text("[Scope]\nCPUWeight=100\n", encoding="utf-8")

            tm_nice = sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-tm-nice.conf"
            tm_nice.write_text("[Service]\nLimitNICE=20\n", encoding="utf-8")

            tm_zram = sys_root / "etc" / "systemd" / "zram-generator.conf.d" / "92-omarchy-tm-recomp.conf"
            tm_zram.parent.mkdir(parents=True)
            tm_zram.write_text("[zram0]\ncompression-algorithm = lzo-rle\n", encoding="utf-8")

            limits = root / "limits"
            limits.write_text("Max nice priority         20                   20                   \n", encoding="utf-8")

            env = {
                **os.environ,
                "XDG_CONFIG_HOME": str(xdg),
                "TM_OS_SYS_ROOT": str(sys_root),
                "TM_OS_PROC_LIMITS": str(limits),
                "TM_OS_USER_STASH": str(user_stash),
                "TM_OS_NONINTERACTIVE": "1",
            }
            st0 = run_status(env)
            self.assertEqual(st0["tm_installed_count"], 3)
            self.assertEqual(st0["suspended_count"], 0)

            r1 = subprocess.run([str(OS_SETUP), "suspend"], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
            # Upstream file untouched; all 3 TM patches moved to reversible stash
            self.assertTrue(up_nice.exists())
            self.assertFalse(tm_cpu.exists())
            self.assertFalse(tm_nice.exists())
            self.assertFalse(tm_zram.exists())
            st1 = run_status(env)
            self.assertEqual(st1["tm_installed_count"], 0)
            self.assertEqual(st1["suspended_count"], 3)

            r2 = subprocess.run([str(OS_SETUP), "restore"], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
            # Exact restoration of all 3 TM patches + upstream still untouched
            self.assertTrue(up_nice.exists())
            self.assertEqual(tm_cpu.read_text(encoding="utf-8"), "[Scope]\nCPUWeight=100\n")
            self.assertEqual(tm_nice.read_text(encoding="utf-8"), "[Service]\nLimitNICE=20\n")
            self.assertEqual(tm_zram.read_text(encoding="utf-8"), "[zram0]\ncompression-algorithm = lzo-rle\n")
            st2 = run_status(env)
            self.assertEqual(st2["tm_installed_count"], 3)
            self.assertEqual(st2["suspended_count"], 0)

    def test_upstream_badges_and_redundant_cleanup_preserve_official_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            sys_root = root / "sysroot"

            # Official Omarchy upstream files (#22607, #23096, #23302)
            up_cpu = sys_root / "etc" / "systemd" / "user" / "app-.scope.d" / "10-omarchy.conf"
            up_cpu.parent.mkdir(parents=True)
            up_cpu.write_text("[Scope]\nCPUWeight=100\n", encoding="utf-8")

            up_nice = sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-nice.conf"
            up_nice.parent.mkdir(parents=True)
            up_nice.write_text("[Service]\nLimitNICE=20\n", encoding="utf-8")

            up_io = sys_root / "etc" / "udev" / "rules.d" / "60-omarchy-io-scheduler.rules"
            up_io.parent.mkdir(parents=True)
            up_io.write_text(
                'ACTION=="add|change", KERNEL=="sd[a-z]*|vd[a-z]*", ATTR{queue/rotational}=="0", ATTR{queue/scheduler}="kyber"\n',
                encoding="utf-8",
            )

            # Redundant local Task Manager duplicates
            tm_cpu = xdg / "systemd" / "user" / "app-.scope.d" / "10-omarchy-cpu.conf"
            tm_cpu.parent.mkdir(parents=True)
            tm_cpu.write_text("[Scope]\nCPUWeight=100\n", encoding="utf-8")

            tm_nice = sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-tm-nice.conf"
            tm_nice.write_text("[Service]\nLimitNICE=20\n", encoding="utf-8")

            limits = root / "limits"
            limits.write_text("Max nice priority         20                   20                   \n", encoding="utf-8")

            env = {
                **os.environ,
                "XDG_CONFIG_HOME": str(xdg),
                "TM_OS_SYS_ROOT": str(sys_root),
                "TM_OS_PROC_LIMITS": str(limits),
                "TM_OS_NONINTERACTIVE": "1",
            }
            st0 = run_status(env)
            self.assertTrue(st0["upstream"]["cpu"]["in_omarchy"])
            self.assertEqual(st0["upstream"]["cpu"]["pr"], 22607)
            self.assertTrue(st0["upstream"]["nice"]["in_omarchy"])
            self.assertEqual(st0["upstream"]["nice"]["pr"], 23096)
            self.assertTrue(st0["upstream"]["io_sched"]["in_omarchy"])
            self.assertEqual(st0["upstream"]["io_sched"]["pr"], 23302)
            self.assertEqual(st0["redundant_count"], 2)
            self.assertEqual(st0["legacy_count"], 0)

            r = subprocess.run([str(OS_SETUP), "cleanup"], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            # Redundant TM copies removed; official Omarchy files untouched
            self.assertFalse(tm_cpu.exists())
            self.assertFalse(tm_nice.exists())
            self.assertTrue(up_cpu.exists())
            self.assertTrue(up_nice.exists())
            self.assertTrue(up_io.exists())

            st1 = run_status(env)
            self.assertEqual(st1["redundant_count"], 0)
            self.assertEqual(st1["tm_installed_count"], 0)
            self.assertEqual(st1["missing_count"], 0)
            self.assertTrue(st1["upstream"]["cpu"]["in_omarchy"])
            self.assertTrue(st1["upstream"]["nice"]["in_omarchy"])
            self.assertTrue(st1["upstream"]["io_sched"]["in_omarchy"])

    def test_apply_backports_all_three_on_older_omarchy_then_cleans_up_after_upgrade(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xdg = root / "xdg"
            xdg.mkdir()
            sys_root = root / "sysroot"
            sys_root.mkdir()
            limits = root / "limits"
            limits.write_text("Max nice priority         0                    0                    \n", encoding="utf-8")

            env = {
                **os.environ,
                "XDG_CONFIG_HOME": str(xdg),
                "TM_OS_SYS_ROOT": str(sys_root),
                "TM_OS_PROC_LIMITS": str(limits),
                "TM_OS_NONINTERACTIVE": "1",
            }
            st0 = run_status(env)
            self.assertEqual(st0["missing_count"], 3)
            self.assertFalse(st0["upstream"]["io_sched"]["in_omarchy"])

            r = subprocess.run([str(OS_SETUP), "apply"], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

            st1 = run_status(env)
            self.assertEqual(st1["missing_count"], 0)
            self.assertEqual(st1["cpu"], "active")
            self.assertEqual(st1["nice"], "installed")
            self.assertEqual(st1["io_sched"], "active")
            self.assertEqual(st1["tm_installed_count"], 3)
            self.assertEqual(st1["redundant_count"], 0)
            self.assertFalse(st1["upstream"]["io_sched"]["in_omarchy"])

            # Simulate user upgrading Omarchy so official upstream files land
            up_cpu = sys_root / "etc" / "systemd" / "user" / "app-.scope.d" / "10-omarchy.conf"
            up_cpu.parent.mkdir(parents=True, exist_ok=True)
            up_cpu.write_text("[Scope]\nCPUWeight=100\n", encoding="utf-8")
            up_nice = sys_root / "etc" / "systemd" / "system" / "user@.service.d" / "28-omarchy-nice.conf"
            up_nice.parent.mkdir(parents=True, exist_ok=True)
            up_nice.write_text("[Service]\nLimitNICE=20\n", encoding="utf-8")
            up_io = sys_root / "etc" / "udev" / "rules.d" / "60-omarchy-io-scheduler.rules"
            up_io.parent.mkdir(parents=True, exist_ok=True)
            up_io.write_text(
                'ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="sd*", ATTR{queue/rotational}=="0", ATTR{queue/scheduler}="kyber"\n',
                encoding="utf-8",
            )

            st2 = run_status(env)
            self.assertEqual(st2["redundant_count"], 3)
            self.assertTrue(st2["upstream"]["io_sched"]["in_omarchy"])

            rc = subprocess.run([str(OS_SETUP), "cleanup"], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(rc.returncode, 0, rc.stdout + rc.stderr)
            st3 = run_status(env)
            self.assertEqual(st3["redundant_count"], 0)
            self.assertEqual(st3["tm_installed_count"], 0)
            self.assertEqual(st3["missing_count"], 0)
            self.assertTrue(up_io.exists())


if __name__ == "__main__":
    unittest.main()
