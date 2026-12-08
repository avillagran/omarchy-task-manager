"""Unit tests for the light engine's pure helpers (mirrors the Rust tests).
Run: python3 -I tests/test_light_engine.py"""
import importlib.util
import os
import tempfile
import unittest
from unittest.mock import patch
from contextlib import ExitStack
import subprocess
import time

_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "bin", "task_manager_light.py")
_spec = importlib.util.spec_from_file_location("tm_light", _path)
tm = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tm)


# Never the user's real runtime dir: every test runs against a private
# temporary one (frozen.json, anr.json, state.lock, ...).
_RT = tempfile.mkdtemp(prefix="tm-test-rt-")
tm._dirs["rt"] = tm._open_child(tm._open_base(_RT, True))
# ...nor the real state dir (governor.json, prefs.json): the same private dir.
tm._dirs["st"] = tm._dirs["rt"]


def tearDownModule():
    """Remove only the regular files this module created (no recursion, no
    symlink following), then the two empty directories."""
    tm._dirs.pop("st", None)
    d = tm._dirs.pop("rt", None)
    if d is not None:
        for name in os.listdir(d.fd):
            try:
                os.unlink(name, dir_fd=d.fd)
            except OSError:
                pass
        os.close(d.fd)
    for p in (os.path.join(_RT, tm.DIR_NAME), _RT):
        try:
            os.rmdir(p)
        except OSError:
            pass


class LightEngine(unittest.TestCase):
    def test_watch_recovers_and_can_freeze_same_app_again(self):
        clock, handler, freezes, resumes = [0.0], [], [], []

        class Paused:
            name, mb = "chrome", 200
            def prune(self):
                return True
            def resume(self):
                resumes.append(clock[0])
                return True

        def freeze(skip):
            self.assertNotIn("chrome", skip)
            freezes.append(clock[0])
            return Paused()

        def sleep(seconds):
            clock[0] += seconds
            if clock[0] >= 40:
                handler[0]()

        def mem():
            critical = clock[0] < 6 or 20 <= clock[0] < 28
            return (16000, 500 if critical else 8000, 0, 0, 0, 0)

        with ExitStack() as stack:
            guard = unittest.mock.Mock()
            guard.suppressed.return_value = False
            sweeps = []
            for name, value in {"runtime": unittest.mock.Mock(), "Governor": unittest.mock.Mock(),
                                "crit_avail_pct": lambda: 6.0, "crit_cpu_pct": lambda: 0.0,
                                "mem_info": mem, "freeze_biggest": freeze,
                                "sample_history": unittest.mock.Mock(),
                                "release_everything": unittest.mock.Mock(),
                                "AnrGuard": lambda _: guard, "LiveAnr": unittest.mock.Mock(),
                                "DialogReaper": unittest.mock.Mock(),
                                "nothing_frozen": lambda: True,
                                "reclaim_sweep": lambda aggressive: sweeps.append(clock[0]) or
                                {"requested_mb": 0, "reclaimed_mb": 0, "avail_before_mb": 1,
                                 "avail_after_mb": 1, "scopes": 0},
                                # The sweep worker runs inline here.
                                "run_background": lambda fn: fn(),
                                }.items():
                stack.enter_context(patch.object(tm, name, value))
            stack.enter_context(patch.dict(os.environ, {}, clear=True))
            stack.enter_context(patch.object(tm.signal, "signal", side_effect=lambda _, fn: handler.append(fn)))
            stack.enter_context(patch.object(tm.time, "monotonic", side_effect=lambda: clock[0]))
            stack.enter_context(patch.object(tm.time, "sleep", side_effect=sleep))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))
            tm.cmd_watch(False)
        self.assertEqual(len(freezes), 2)
        self.assertEqual(len(resumes), 2)
        # Reclaim-before-freeze: one sweep 2 s into each episode, before the
        # freeze at 5 s.
        self.assertEqual(len(sweeps), 2)
        self.assertLess(sweeps[0], freezes[0])
        self.assertLess(sweeps[1], freezes[1])
        # The ANR dialog was switched off while apps were frozen.
        self.assertTrue(guard.suppress.called)
        self.assertGreaterEqual(resumes[0], 16)
        self.assertGreaterEqual(resumes[1], 38)
        self.assertLess(resumes[0], freezes[1])

    def test_auto_resume_real_child_and_reject_wrong_starttime(self):
        child = subprocess.Popen(["/usr/bin/sleep", "30"])
        def wait_stopped(wanted):
            deadline = time.monotonic() + 2
            while time.monotonic() < deadline:
                if tm.pid_stopped(child.pid) == wanted:
                    return
                time.sleep(0.005)
            self.fail("child did not reach expected stop state")
        try:
            st = tm.start_time(child.pid)
            self.assertIsNotNone(st)
            self.assertTrue(tm.signal_pid(child.pid, st, tm.signal.SIGSTOP))
            wait_stopped(True)
            with patch.object(tm, "marker_remove"):
                # A recorded start time that is not this process: that process
                # is gone (cleared), and the live one is never signalled.
                tm.marker_store(tm.marker_parse({}))
                self.assertTrue(tm.marker_add_pid(child.pid, st + 1))
                wrong = tm.AutoPause("child", 0, ([], []), ([(child.pid, st + 1)], []), tm.marker_load_opt())
                self.assertTrue(wrong.resume())
                self.assertTrue(tm.pid_stopped(child.pid))
                self.assertTrue(tm.marker_add_pid(child.pid, st))
                correct = tm.AutoPause("child", 0, ([], []), ([(child.pid, st)], []), tm.marker_load_opt())
                self.assertTrue(correct.resume())
                wait_stopped(False)
                # The same process can be stopped and recovered a second time.
                self.assertTrue(tm.signal_pid(child.pid, st, tm.signal.SIGSTOP))
                wait_stopped(True)
                self.assertTrue(tm.marker_add_pid(child.pid, st))
                again = tm.AutoPause("child", 0, ([], []), ([(child.pid, st)], []), tm.marker_load_opt())
                self.assertTrue(again.resume())
                wait_stopped(False)
        finally:
            child.kill()
            child.wait()

    def test_recovery_waits_restarts_and_spaces_apps(self):
        r = tm.Recovery()
        self.assertFalse(r.ready(0, True))
        self.assertFalse(r.ready(9.5, True))
        self.assertFalse(r.ready(10, False))
        self.assertFalse(r.ready(11, True))
        self.assertFalse(r.ready(20.5, True))
        self.assertTrue(r.ready(21, True))
        self.assertFalse(r.ready(21.5, True))
        self.assertTrue(r.ready(31, True))
        self.assertFalse(r.ready(32, False))

    def test_recovery_requires_memory_psi_and_cpu_headroom(self):
        good = (16000, 30.0, 0.0, 0.0, 50.0, 90.0, 6.0, 12.0)
        self.assertTrue(tm.recovery_healthy(*good))
        for index, value in ((0, 0), (1, 12.0), (2, 10.0), (3, 1.0), (4, 80.0), (6, 21.0)):
            args = list(good)
            args[index] = value
            self.assertFalse(tm.recovery_healthy(*args), args)
        args = list(good)
        args[4:6] = [100.0, 0.0]
        self.assertTrue(tm.recovery_healthy(*args))

    def test_auto_pause_owns_only_new_markers(self):
        before = ([(10, 1)], ["manual"])
        after = ([(10, 1), (20, 2)], ["manual", "auto"])
        p = tm.AutoPause("browser", 100, before, after)
        rec = ("1073741824", 48 * tm.MIB)
        files = {"memory.high": str(48 * tm.MIB), "cgroup.freeze": "0", "cgroup.events": "populated 1\nfrozen 0"}
        dropped = []

        def update(fn):
            m = {"pids": [(10, 1), (20, 2)], "scopes": ["manual", "auto"], "high": {}, "legacy": []}
            fn(m)
            dropped.append(m)
            return m
        with patch.object(tm, "cg_write", return_value=True) as cg, \
                patch.object(tm, "marker_load_opt", return_value={"pids": [(10, 1), (20, 2)], "scopes": ["manual", "auto"],
                                                                   "high": {"auto": rec}, "legacy": []}), \
                patch.object(tm, "cg_exists", return_value=True), \
                patch.object(tm, "read_trim", side_effect=lambda path, *a: files.get(path.rsplit("/", 1)[-1])), \
                patch.object(tm, "cont_pid_confirmed", return_value=True) as cont, \
                patch.object(tm, "marker_update", side_effect=update):
            self.assertTrue(p.resume())
            # The user's own memory.high comes back, not a blanket "max".
            self.assertEqual(cg.call_args_list, [unittest.mock.call("auto", "memory.high", "1073741824"),
                                               unittest.mock.call("auto", "cgroup.freeze", "0")])
            cont.assert_called_once_with(20, 2)
            # Only the auto-pause's own entries leave frozen.json.
            self.assertEqual((dropped[0]["pids"], dropped[0]["scopes"]), ([(10, 1)], ["manual"]))

    def test_auto_pause_drops_manual_thaw_and_reused_pid(self):
        p = tm.AutoPause("browser", 100, ([], []), ([(20, 2)], ["auto"]))
        with patch.object(tm, "reconcile_markers") as rec, \
                patch.object(tm, "marker_load_opt", return_value={"pids": [(20, 2)], "scopes": [], "high": {},
                                                                   "legacy": []}), \
                patch.object(tm, "pid_seen", return_value=tm.SEEN_GONE), \
                patch.object(tm, "signal_pid") as sig:
            self.assertFalse(p.prune())
            rec.assert_called_once_with()       # stale entries leave frozen.json first
            self.assertTrue(p.resume())
            sig.assert_not_called()

    def test_auto_pause_retries_failed_thaw_without_signalling_reuse(self):
        p = tm.AutoPause("browser", 100, ([], []), ([(20, 2)], ["auto"]))
        floor = tm.MemProfile.current().freeze_floor_bytes()
        legacy = tm.marker_parse({"pids": [[20, 2]], "scopes": ["auto"]})
        legacy["scopes"], legacy["legacy"] = ["auto"], ["auto"]     # cg_path_ok drops "auto"
        with patch.object(tm, "cg_write", return_value=False) as cg, \
                patch.object(tm, "marker_load_opt", return_value=legacy), \
                patch.object(tm, "cg_exists", return_value=True), \
                patch.object(tm, "read_trim", return_value=str(tm.align_high(floor))), \
                patch.object(tm, "signal_pid", return_value=False), \
                patch.object(tm, "marker_update") as upd:
            self.assertFalse(p.resume())
            # Ambiguous legacy v1 memory.high is preserved, and thaw is attempted on cgroup.freeze.
            self.assertEqual(cg.call_args_list, [unittest.mock.call("auto", "cgroup.freeze", "0")])
            self.assertEqual(p.pids, [(20, 2)])
            self.assertEqual(p.scopes, ["auto"])
            upd.assert_not_called()

    def test_targets(self):
        self.assertEqual(tm.parse_target("1234"), (1234, None))
        self.assertEqual(tm.parse_target("1234:987654"), (1234, 987654))
        for bad in ("1234:", ":5", "-5", "1", "12x", "99999999999", "12:3:4", "١٢٣"):
            self.assertIsNone(tm.parse_target(bad), bad)

    def test_starttime(self):
        stat = "4242 (Web (Content) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 6 0 0 20 0 1 0 778899 1000 50"
        self.assertEqual(tm.parse_starttime(stat), 778899)
        self.assertIsNone(tm.parse_starttime(stat.replace(") S", ") Z")))
        self.assertIsNone(tm.parse_starttime("garbage"))

    def test_prefs(self):
        self.assertIs(tm.pref_value("bool", "1"), True)
        self.assertIsNone(tm.pref_value("bool", "yes"))
        self.assertEqual(tm.pref_value("mode", "graph"), "graph")
        self.assertIsNone(tm.pref_value("mode", "x"))
        self.assertIsNone(tm.pref_value("px", "200"))
        self.assertIsNone(tm.pref_value("ram", "100"))
        self.assertEqual(tm.pref_value("cpu", "0"), 0)
        self.assertEqual(tm.pref_value("engine", "light"), "light")
        self.assertIsNone(tm.pref_value("engine", "rust"))

    def test_freeze_only_at_real_scarcity(self):
        self.assertFalse(tm.freeze_critical(17.0, 6.0, 45.8, 30.0))
        self.assertFalse(tm.freeze_critical(55.8, 6.0, 90.0, 30.0))
        self.assertTrue(tm.freeze_critical(5.0, 6.0, 0.0, 30.0))
        self.assertTrue(tm.freeze_critical(8.0, 6.0, 35.0, 30.0))
        self.assertFalse(tm.freeze_critical(8.0, 6.0, 15.0, 30.0))

    def test_cgroup_paths(self):
        root = tm.user_root()
        self.assertTrue(tm.cg_path_ok(root + "/app.slice/app-x.scope"))
        self.assertFalse(tm.cg_path_ok(root))
        self.assertFalse(tm.cg_path_ok(root + "/../x"))
        self.assertFalse(tm.cg_path_ok("/system.slice/x.service"))
        self.assertFalse(tm.cg_path_ok(None))

    def test_addresses(self):
        self.assertTrue(tm.valid_address("0xaaab0a3c8500"))
        for bad in ("0x", "0xzz", '0x1" }) os.exit() --', None):
            self.assertFalse(tm.valid_address(bad))

    def test_reset_worker_match(self):
        self.assertTrue(tm.is_normal_reset(["/x/bin/task-manager", "shell-reset"]))
        self.assertTrue(tm.is_normal_reset(["/usr/bin/python3", "-I", "-S", "/x/bin/task_manager_light.py", "shell-reset"]))
        self.assertFalse(tm.is_normal_reset(["/x/bin/task-manager", "shell-reset", "force"]))
        self.assertFalse(tm.is_normal_reset(["vim", "shell-reset"]))

    # Governor: mirrors the tests in bin/task-manager-rs/src/governor.rs.
    def test_gov_level_hysteresis(self):
        p = tm.MemProfile.for_total_mb(16 * 1024)
        L = lambda a, s, prev: tm.gov_level(p, a, s, prev)
        self.assertEqual(L(40.0, 0.0, "calm"), "calm")
        self.assertEqual(L(24.0, 0.0, "calm"), "elevated")
        self.assertEqual(L(30.0, 25.0, "calm"), "elevated")
        self.assertEqual(L(50.0, 80.0, "calm"), "calm")
        self.assertEqual(L(27.0, 0.0, "elevated"), "elevated")
        self.assertEqual(L(31.0, 0.0, "elevated"), "calm")
        self.assertEqual(L(13.0, 0.0, "elevated"), "critical")
        self.assertEqual(L(17.0, 0.0, "critical"), "critical")
        self.assertEqual(L(19.0, 0.0, "critical"), "elevated")
        big = tm.MemProfile.for_total_mb(64 * 1024)
        self.assertEqual(tm.gov_level(big, 20.0, 0.0, "calm"), "calm")
        self.assertEqual(tm.gov_level(big, 7.0, 0.0, "calm"), "critical")

    def test_gov_squeeze(self):
        p = tm.MemProfile.for_total_mb(16 * 1024)
        N = lambda *a: tm.gov_next_high(*a, p)
        M, g = tm.MIB, 1024 * tm.MIB
        a = N(4 * g, None, "elevated", True, 0.0, 0)
        self.assertEqual(a[0], "set")
        self.assertTrue(3 * g < a[1] < 4 * g)
        self.assertLess(N(4 * g, None, "critical", True, 0.0, 0)[1], a[1])
        self.assertEqual(N(250 * M, p.floor_bytes(), "critical", True, 0.0, 0), ("keep",))
        self.assertEqual(N(100 * M, None, "critical", True, 0.0, 0), ("keep",))
        self.assertEqual(N(g // 2, 2 * g, "critical", True, 0.0, 0), ("keep",))
        b = N(2 * g, 2 * g, "elevated", True, 0.0, 0)
        self.assertTrue(b[0] == "set" and g < b[1] < 2 * g)
        self.assertEqual(N(g, g, "critical", True, 0.0, 2 * g), ("keep",))
        self.assertEqual(N(3 * g, None, "critical", True, 0.0, 8 * g), ("keep",))
        self.assertEqual(N(4 * g, 4 * g, "critical", True, 0.0, 8 * g), ("keep",))
        self.assertEqual(N(g, g, "critical", True, 55.0, 0), ("set", g + g // 16))
        self.assertEqual(N(g, None, "critical", True, 55.0, 0), ("keep",))
        self.assertEqual(N(g, g, "calm", False, 0.0, 0), ("set", g + g // 4))
        self.assertEqual(N(g, g + 400 * M, "calm", False, 0.0, 0), ("release",))
        self.assertEqual(N(g, None, "calm", False, 0.0, 0), ("keep",))
        p8 = tm.MemProfile.for_total_mb(8192)
        v = tm.gov_next_high(200 * M, 200 * M, "critical", True, 0.0, 0, p8)
        self.assertTrue(v[0] == "set" and p8.floor_bytes() <= v[1] < 200 * M)

    def test_gov_reclaim_chunks(self):
        p = tm.MemProfile.for_total_mb(16 * 1024)
        R, M = (lambda cur, psi, left, lvl="elevated", gentle=False:
                tm.gov_reclaim_chunk(cur, psi, left, lvl, gentle, p)), tm.MIB
        self.assertEqual(R(100 * M, 0.0, 1024 * M), 0)
        self.assertEqual(R(2048 * M, 0.0, 1024 * M), tm.RECLAIM_CHUNK_ELEVATED)
        self.assertEqual(R(4096 * M, 0.0, 1024 * M, "critical"), tm.RECLAIM_CHUNK_CRITICAL)
        self.assertEqual(R(4096 * M, 0.0, 1024 * M, "critical", True), tm.RECLAIM_CHUNK_CRITICAL // 2)
        self.assertEqual(R(400 * M, 0.0, 1024 * M), 20 * M)
        self.assertEqual(R(2048 * M, 0.0, 10 * M), 10 * M)
        self.assertEqual(R(2048 * M, 30.0, 1024 * M), 0)

    def test_filecache_guard(self):
        self.assertTrue(tm.filecache_low(16384, 2400, "auto", 1, 4096))
        self.assertFalse(tm.filecache_low(16384, 4400, "auto", 1, 4096))
        self.assertFalse(tm.filecache_low(16384, 2000, "auto", 100, 4096))
        self.assertFalse(tm.filecache_low(16384, 1500, "conservative", 1, 4096))
        self.assertFalse(tm.filecache_low(16384, 1500, "off", 1, 4096))
        self.assertTrue(tm.filecache_low(16384, 3300, "proactive", 1, 4096))
        self.assertFalse(tm.filecache_low(16384, 3300, "auto", 1, 4096))
        self.assertFalse(tm.filecache_low(16384, 1500, "auto", 1, 512))
        p = tm.MemProfile.for_total_mb(16 * 1024)
        self.assertIsNone(tm.calm_filecache_reclaim("foreground", True, p))
        self.assertIsNone(tm.calm_filecache_reclaim("protected", False, p))
        self.assertIsNone(tm.calm_filecache_reclaim("helper", True, p))
        b = tm.calm_filecache_reclaim("batch", False, p)
        self.assertTrue(b["gentle"] and b["per_idle_cap"] and b["swappiness"] == tm.SWAPPINESS_ELEVATED)

    def test_ecore_uclamp_and_qos_app_nap(self):
        self.assertIsNone(tm.ecore_uclamp_from_caps([1024] * 24))
        self.assertEqual(tm.ecore_uclamp_from_caps([480, 480, 480, 480, 1024, 1024, 1024, 1024]), 46)
        self.assertEqual(tm.ecore_uclamp_from_caps([100, 1024]), 25)
        self.assertEqual(tm.ecore_uclamp_from_caps([900, 1024]), 65)
        self.assertIsNone(tm.ecore_uclamp_from_caps([]))

        p = tm.MemProfile.for_total_mb(16 * 1024)
        ecore = 46
        self.assertEqual(tm.gov_qos_policy("foreground", "elevated", True, False, 0, p, "auto", ecore),
                         (tm.CPU_WEIGHT_FOREGROUND, None))
        self.assertEqual(tm.gov_qos_policy("foreground", "calm", True, False, 0, p, "auto", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("batch", "calm", False, False, 999, p, "auto", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("batch", "elevated", False, False, 0, p, "auto", ecore),
                         (tm.CPU_WEIGHT_BATCH_ELEVATED, ecore))
        self.assertEqual(tm.gov_qos_policy("batch", "critical", False, False, 0, p, "auto", ecore),
                         (tm.CPU_WEIGHT_BATCH_CRITICAL, ecore))
        self.assertEqual(tm.gov_qos_policy("interactive", "elevated", False, False, 30, p, "auto", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("interactive", "elevated", False, False, 60, p, "auto", ecore),
                         (tm.CPU_WEIGHT_NAPPED, ecore))
        self.assertEqual(tm.gov_qos_policy("interactive", "elevated", True, False, 600, p, "auto", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("interactive", "critical", False, True, 600, p, "proactive", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("interactive", "calm", False, False, 120, p, "proactive", ecore),
                         (tm.CPU_WEIGHT_NAPPED, ecore))
        self.assertEqual(tm.gov_qos_policy("interactive", "calm", False, False, 120, p, "auto", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("protected", "critical", False, False, 999, p, "proactive", ecore),
                         (None, None))
        self.assertEqual(tm.gov_qos_policy("batch", "critical", False, False, 999, p, "off", ecore),
                         (None, None))

    def test_fg_memory_low_and_uclamp_eq(self):
        M, g = tm.MIB, 1024 * tm.MIB
        self.assertIsNone(tm.fg_memory_low(768 * M, 2 * g, "calm"))
        self.assertIsNone(tm.fg_memory_low(64 * M, 2 * g, "elevated"))
        self.assertEqual(tm.fg_memory_low(768 * M, 2 * g, "elevated"), 256 * M)
        self.assertEqual(tm.fg_memory_low(768 * M, 200 * M, "critical"), 100 * M)
        self.assertTrue(tm._uclamp_eq("46.09", "46.00"))
        self.assertFalse(tm._uclamp_eq("max", "46.00"))

    def test_drm_fdinfo_and_effective_avail(self):
        asahi = "pos:\t0\ndrm-driver:\tasahi\ndrm-client-id:\t42\ndrm-resident-memory:\t294912 KiB\ndrm-shared-memory:\t8192 KiB\n"
        self.assertEqual(tm.parse_drm_fdinfo(asahi), ("asahi:42", 294912))
        amd = "drm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-resident-vram:\t128 MiB\ndrm-resident-gtt:\t64 MiB\n"
        self.assertEqual(tm.parse_drm_fdinfo(amd), ("amdgpu:7", (128 + 64) * 1024))
        by = "drm-driver:\txe\ndrm-client-id:\t3\ndrm-resident-system:\t4194304 B\n"
        self.assertEqual(tm.parse_drm_fdinfo(by), ("xe:3", 4096))
        self.assertIsNone(tm.parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n"))
        self.assertIsNone(tm.parse_drm_fdinfo("drm-driver:\tasahi\ndrm-resident-memory:\t1024 KiB\n"))

        self.assertAlmostEqual(tm.effective_avail_pct(16000, 4000, 7500, False, 0.0), 25.0, places=2)
        eff = tm.effective_avail_pct(16000, 4000, 7500, True, 0.0)
        self.assertTrue(45.0 < eff < 55.0)
        self.assertAlmostEqual(tm.effective_avail_pct(16000, 4000, 7500, True, 12.0), 25.0, places=2)
        self.assertEqual(tm.effective_avail_pct(0, 0, 0, True, 0.0), 0.0)


if __name__ == "__main__":
    unittest.main()
