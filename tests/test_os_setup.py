import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "bin" / "task-manager-os-setup.sh"


class OsSetupTests(unittest.TestCase):
    def _run_status(self, env_extra):
        env = dict(os.environ)
        env.update(env_extra)
        proc = subprocess.run(
            ["bash", str(SCRIPT), "status"],
            env=env,
            capture_output=True,
            text=True,
            check=True,
            timeout=5,
        )
        return json.loads(proc.stdout.strip())

    def test_bash_syntax_valid(self):
        proc = subprocess.run(["bash", "-n", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_fresh_16gb_host_reports_missing_patches(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            sysroot = root / "sysroot"
            home.mkdir()
            sysroot.mkdir()
            meminfo = root / "meminfo"
            meminfo.write_text("MemTotal:       16384000 kB\n", encoding="utf-8")
            cg = root / "cgroup.controllers"
            cg.write_text("cpu memory pids\n", encoding="utf-8")
            zram = root / "zram0"
            zram.mkdir()
            (zram / "recompress").write_text("", encoding="utf-8")
            (zram / "recomp_algorithm").write_text("", encoding="utf-8")
            thp = root / "thp"
            thp.mkdir()
            (thp / "enabled").write_text("[madvise]\n", encoding="utf-8")
            mglru = root / "lru_enabled"
            mglru.write_text("0x0000\n", encoding="utf-8")
            limits = root / "limits"
            limits.write_text("Max nice priority         0                    0\n", encoding="utf-8")

            st = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st["cpu"], "missing")
            self.assertEqual(st["io"], "missing")
            self.assertEqual(st["nice"], "missing")
            self.assertEqual(st["zram"], "missing")
            self.assertEqual(st["thp"], "missing")
            self.assertEqual(st["mglru"], "missing")
            self.assertEqual(st["missing_count"], 6)
            self.assertEqual(st["tm_installed_count"], 0)
            self.assertFalse(st["needs_reboot"])

    def test_low_ram_host_marks_zram_na_and_detects_pre_reboot_installed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            sysroot = root / "sysroot"
            (home / ".config/systemd/user/app-.scope.d").mkdir(parents=True)
            (home / ".config/systemd/user/app-.scope.d/10-omarchy-cpu.conf").write_text("[Scope]\nCPUWeight=100\n")
            (sysroot / "etc/systemd/system/user@.service.d").mkdir(parents=True)
            (sysroot / "etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf").write_text("[Service]\nDelegate=io\n")
            (sysroot / "etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf").write_text("[Service]\nLimitNICE=20\n")
            meminfo = root / "meminfo"
            meminfo.write_text("MemTotal:        7680000 kB\n", encoding="utf-8")
            cg = root / "cgroup.controllers"
            cg.write_text("cpu memory pids\n", encoding="utf-8")
            zram = root / "zram0"
            zram.mkdir()
            (zram / "recompress").write_text("", encoding="utf-8")
            thp = root / "thp_missing"
            mglru = root / "lru_enabled"
            mglru.write_text("0x0007\n", encoding="utf-8")
            limits = root / "limits"
            limits.write_text("Max nice priority         0                    0\n", encoding="utf-8")

            st = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st["cpu"], "active")
            self.assertEqual(st["io"], "installed")
            self.assertEqual(st["nice"], "installed")
            self.assertEqual(st["zram"], "na")
            self.assertEqual(st["thp"], "na")
            self.assertEqual(st["mglru"], "active")
            self.assertEqual(st["missing_count"], 0)
            self.assertEqual(st["tm_installed_count"], 3)
            self.assertTrue(st["needs_reboot"])

    def test_upstream_patches_count_as_active_without_tm_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            sysroot = root / "sysroot"
            home.mkdir()
            (sysroot / "etc/systemd/user/app-.scope.d").mkdir(parents=True)
            (sysroot / "etc/systemd/user/app-.scope.d/10-omarchy.conf").write_text("[Scope]\nCPUWeight=100\n")
            (sysroot / "etc/systemd/system/user@.service.d").mkdir(parents=True)
            (sysroot / "etc/systemd/system/user@.service.d/25-omarchy-io.conf").write_text("[Service]\nDelegate=io\n")
            (sysroot / "etc/systemd/system/user@.service.d/28-omarchy-nice.conf").write_text("[Service]\nLimitNICE=20\n")
            (sysroot / "etc/systemd/system/omarchy-zram-recompress.timer").write_text("[Timer]\n")
            (sysroot / "etc/tmpfiles.d").mkdir(parents=True)
            (sysroot / "etc/tmpfiles.d/omarchy-thp.conf").write_text("w /sys/kernel/mm/transparent_hugepage/enabled - - - - madvise\n")
            meminfo = root / "meminfo"
            meminfo.write_text("MemTotal:       32768000 kB\n", encoding="utf-8")
            cg = root / "cgroup.controllers"
            cg.write_text("cpu io memory pids\n", encoding="utf-8")
            zram = root / "zram0"
            zram.mkdir()
            (zram / "recompress").write_text("", encoding="utf-8")
            thp = root / "thp"
            thp.mkdir()
            (thp / "enabled").write_text("[madvise]\n", encoding="utf-8")
            (thp / "hpage_pmd_size").write_text("2097152\n", encoding="utf-8")
            mglru = root / "lru_enabled"
            mglru.write_text("0x0007\n", encoding="utf-8")
            limits = root / "limits"
            limits.write_text("Max nice priority         20                   20\n", encoding="utf-8")

            st = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st["cpu"], "active")
            self.assertEqual(st["thp"], "active")
            self.assertEqual(st["nice"], "active")
            self.assertEqual(st["missing_count"], 0)
            self.assertEqual(st["tm_installed_count"], 0)
            self.assertFalse(st["needs_reboot"])

            # On 16K-page kernels (PMD > 2 MiB), upstream tmpfiles madvise is not
            # enough, so the PMD-aware THP override should still be offered.
            (thp / "hpage_pmd_size").write_text("33554432\n", encoding="utf-8")
            st16k = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st16k["thp"], "missing")

            # Missing hpage_pmd_size is reported as missing (apply script conservatively leaves enabled untouched).
            (thp / "hpage_pmd_size").unlink()
            st_nopmd = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st_nopmd["thp"], "missing")

            # Upstream tmpfiles with [always] instead of [madvise] is not active.
            (thp / "hpage_pmd_size").write_text("2097152\n", encoding="utf-8")
            (thp / "enabled").write_text("[always] madvise never\n", encoding="utf-8")
            st_always = self._run_status({
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "TM_OS_SYS_ROOT": str(sysroot),
                "TM_OS_PROC_MEMINFO": str(meminfo),
                "TM_OS_CGROUP_CTRL": str(cg),
                "TM_OS_ZRAM_SYSFS": str(zram),
                "TM_OS_THP_SYSFS": str(thp),
                "TM_OS_MGLRU_FILE": str(mglru),
                "TM_OS_PROC_LIMITS": str(limits),
            })
            self.assertEqual(st_always["thp"], "missing")

    def test_embedded_thp_script_handles_pmd_and_unknown_safely(self):
        script_src = SCRIPT.read_text(encoding="utf-8")
        marker = 'write_root_file "$SYS_THP_BIN" 0755 <<\'EOF\'\n'
        start = script_src.index(marker) + len(marker)
        end = script_src.index("\nEOF\n", start)
        thp_body = script_src[start:end] + "\n"

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            helper = root / "thp-tune.sh"
            helper.write_text(thp_body, encoding="utf-8")
            helper.chmod(0o755)
            cmdline = root / "cmdline"
            cmdline.write_text("quiet splash\n", encoding="utf-8")
            meminfo = root / "meminfo"
            meminfo.write_text("MemTotal:       32768000 kB\n", encoding="utf-8")

            # 1. Missing/0 hpage_pmd_size must NOT touch `enabled` (only khugepaged/defrag).
            thp = root / "thp_missing"
            (thp / "khugepaged").mkdir(parents=True)
            (thp / "enabled").write_text("madvise\n", encoding="utf-8")
            (thp / "khugepaged" / "defrag").write_text("1\n", encoding="utf-8")
            r = subprocess.run(
                ["bash", str(helper)],
                env={
                    **os.environ,
                    "OMARCHY_THP_SYSFS": str(thp),
                    "OMARCHY_THP_MEMINFO": str(meminfo),
                    "OMARCHY_THP_CMDLINE": str(cmdline),
                },
                check=True,
            )
            self.assertEqual(r.returncode, 0)
            self.assertEqual((thp / "enabled").read_text(encoding="utf-8").strip(), "madvise")
            self.assertEqual((thp / "khugepaged" / "defrag").read_text(encoding="utf-8").strip(), "0")

            # 2. 16K-page (32 MiB PMD) + 32 GB RAM -> enabled=never, 2M/64K=madvise, 32M=inherit.
            thp16 = root / "thp_16k"
            (thp16 / "khugepaged").mkdir(parents=True)
            for sz in ("64kB", "2048kB", "32768kB", "16384kB"):
                (thp16 / f"hugepages-{sz}").mkdir()
                (thp16 / f"hugepages-{sz}" / "enabled").write_text("inherit\n", encoding="utf-8")
            (thp16 / "hpage_pmd_size").write_text("33554432\n", encoding="utf-8")
            (thp16 / "enabled").write_text("madvise\n", encoding="utf-8")
            (thp16 / "khugepaged" / "defrag").write_text("1\n", encoding="utf-8")
            subprocess.run(
                ["bash", str(helper)],
                env={
                    **os.environ,
                    "OMARCHY_THP_SYSFS": str(thp16),
                    "OMARCHY_THP_MEMINFO": str(meminfo),
                    "OMARCHY_THP_CMDLINE": str(cmdline),
                },
                check=True,
            )
            self.assertEqual((thp16 / "enabled").read_text(encoding="utf-8").strip(), "never")
            self.assertEqual((thp16 / "hugepages-2048kB" / "enabled").read_text(encoding="utf-8").strip(), "madvise")
            self.assertEqual((thp16 / "hugepages-32768kB" / "enabled").read_text(encoding="utf-8").strip(), "inherit")
            self.assertEqual((thp16 / "hugepages-16384kB" / "enabled").read_text(encoding="utf-8").strip(), "never")


if __name__ == "__main__":
    unittest.main()
