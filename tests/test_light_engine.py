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

    def test_refault_guard_follows_the_refault_rate(self):
        # 1000 pages of 16 KiB read back in 2 s = 7.8 MiB/s; 4 KiB pages a quarter of that.
        self.assertAlmostEqual(tm.refault_rate_mb_s(5000, 6000, 2.0, 16384), 7.8125)
        self.assertAlmostEqual(tm.refault_rate_mb_s(5000, 6000, 2.0, 4096), 1.953125)
        # A counter that went backwards, or no elapsed time, is no signal.
        self.assertEqual(tm.refault_rate_mb_s(6000, 5000, 2.0, 4096), 0.0)
        self.assertEqual(tm.refault_rate_mb_s(5000, 6000, 0.0, 4096), 0.0)
        # Smoothing: one burst does not jump straight to its value.
        self.assertAlmostEqual(tm.refault_smooth(0.0, 10.0), 4.0)
        self.assertAlmostEqual(tm.refault_smooth(4.0, 0.0), 2.4)
        self.assertEqual(tm.parse_refault_file(
            "nr_free_pages 12\nworkingset_refault_anon 7\nworkingset_refault_file 108358180\n"), 108358180)
        self.assertIsNone(tm.parse_refault_file("nr_free_pages 12\n"))
        self.assertIsNone(tm.parse_refault_file(None))

        G = tm.refault_guard
        # vm.swappiness=1 and 4 GiB of free zram: on at 4 MiB/s, holds down to 1.
        self.assertFalse(G(False, 3.9, "auto", 1, 4096))
        self.assertTrue(G(False, 4.0, "auto", 1, 4096))
        self.assertTrue(G(True, 1.0, "auto", 1, 4096))
        self.assertFalse(G(True, 0.9, "auto", 1, 4096))
        # Proactive reacts earlier.
        self.assertTrue(G(False, 2.0, "proactive", 1, 4096))
        self.assertFalse(G(False, 2.0, "auto", 1, 4096))
        # Conservative and off never run it; nor does a kernel already
        # balancing by itself (swappiness 100), an unreadable swappiness,
        # or less than 1 GiB of swap to compress into.
        self.assertFalse(G(False, 50.0, "conservative", 1, 4096))
        self.assertFalse(G(False, 50.0, "off", 1, 4096))
        self.assertFalse(G(False, 50.0, "auto", 100, 4096))
        self.assertFalse(G(True, 50.0, "auto", -1, 4096))
        self.assertFalse(G(True, 50.0, "auto", None, 4096))
        self.assertFalse(G(True, 50.0, "auto", 1, 512))

        p = tm.MemProfile.for_total_mb(16 * 1024)
        self.assertIsNone(tm.calm_filecache_reclaim("foreground", True, p))
        self.assertIsNone(tm.calm_filecache_reclaim("protected", False, p))
        self.assertIsNone(tm.calm_filecache_reclaim("helper", True, p))
        b = tm.calm_filecache_reclaim("batch", False, p)
        self.assertTrue(b["gentle"] and b["per_idle_cap"] and b["swappiness"] == tm.SWAPPINESS_ANON_ONLY)

    def test_ecore_uclamp_and_qos_app_nap(self):
        self.assertIsNone(tm.ecore_uclamp_from_caps([1024] * 24))
        self.assertEqual(tm.ecore_uclamp_from_caps([480, 480, 480, 480, 1024, 1024, 1024, 1024]), 46)
        self.assertEqual(tm.ecore_uclamp_from_caps([100, 1024]), 25)
        self.assertEqual(tm.ecore_uclamp_from_caps([900, 1024]), 65)
        self.assertIsNone(tm.ecore_uclamp_from_caps([]))

        p = tm.MemProfile.for_total_mb(16 * 1024)
        ecore = 46
        hidden = lambda idle_s: tm.qos_facts(False, False, False, idle_s)
        focused = tm.qos_facts(True, True, False, 0)
        boost, nap, none = (tm.CPU_WEIGHT_FOREGROUND, None), (tm.CPU_WEIGHT_NAPPED, ecore), tm.QOS_NONE
        q = lambda cls, level, cpu_busy, f, mode: tm.gov_qos_policy(cls, level, cpu_busy, f, p, mode, ecore)

        # Foreground: boosted under memory pressure OR CPU contention, never clamped.
        self.assertEqual(q("foreground", "elevated", False, focused, "auto"), boost)
        self.assertEqual(q("foreground", "calm", True, focused, "auto"), boost)
        self.assertEqual(q("foreground", "calm", False, focused, "auto"), none)
        # Batch: full speed when nothing is contended; yields otherwise.
        self.assertEqual(q("batch", "calm", False, hidden(999), "auto"), none)
        self.assertEqual(q("batch", "elevated", False, hidden(0), "auto"), (tm.CPU_WEIGHT_BATCH_ELEVATED, ecore))
        self.assertEqual(q("batch", "critical", False, hidden(0), "auto"), (tm.CPU_WEIGHT_BATCH_CRITICAL, ecore))
        # CPU contention alone: by weight only. The clamp would slow a build
        # down even with every other core idle.
        self.assertEqual(q("batch", "calm", True, hidden(0), "auto"), (tm.CPU_WEIGHT_BATCH_ELEVATED, None))
        # Services are never demoted (an input method is a .service too).
        self.assertEqual(q("service", "calm", True, hidden(999), "auto"), none)
        self.assertEqual(q("service", "elevated", False, hidden(999), "auto"), none)
        self.assertEqual(q("service", "critical", True, hidden(999), "proactive"), none)
        # An app with no window on screen naps after its idle delay, under memory pressure...
        self.assertEqual(q("interactive", "elevated", False, hidden(30), "auto"), none)
        self.assertEqual(q("interactive", "elevated", False, hidden(60), "auto"), nap)
        self.assertEqual(q("helper", "elevated", True, hidden(60), "auto"), nap)
        self.assertEqual(q("interactive", "critical", False, hidden(20), "auto"), nap)
        # ...not because a build is keeping the CPUs busy (music on another workspace).
        self.assertEqual(q("helper", "calm", True, hidden(999), "auto"), none)
        self.assertEqual(q("interactive", "calm", True, hidden(999), "auto"), none)
        # Never while it has a window on screen, the focus, or is a terminal.
        on_screen = tm.qos_facts(False, True, False, 600)
        self.assertEqual(q("interactive", "critical", True, on_screen, "proactive"), none)
        self.assertEqual(q("interactive", "elevated", False, tm.qos_facts(True, True, False, 600), "auto"), none)
        terminal = tm.qos_facts(False, False, True, 600)
        self.assertEqual(q("interactive", "critical", True, terminal, "proactive"), none)
        # Proactive naps long-hidden apps even with nothing contended; auto does not.
        self.assertEqual(q("interactive", "calm", False, hidden(120), "proactive"), nap)
        self.assertEqual(q("interactive", "calm", False, hidden(119), "proactive"), none)
        self.assertEqual(q("interactive", "calm", False, hidden(120), "auto"), none)
        # Protected and off are always untouched.
        self.assertEqual(q("protected", "critical", True, hidden(999), "proactive"), none)
        self.assertEqual(q("batch", "critical", True, hidden(999), "off"), none)
        self.assertTrue(tm._uclamp_eq("46.09", "46.00"))
        self.assertFalse(tm._uclamp_eq("max", "46.00"))

    def test_cpu_gate_and_window_visibility(self):
        # Auto: on at 20% CPU pressure, holds down to 10%.
        self.assertFalse(tm.cpu_busy_next(False, 19.9, "auto"))
        self.assertTrue(tm.cpu_busy_next(False, 20.0, "auto"))
        self.assertTrue(tm.cpu_busy_next(True, 10.0, "auto"))
        self.assertFalse(tm.cpu_busy_next(True, 9.9, "auto"))
        self.assertTrue(tm.cpu_busy_next(False, 10.0, "proactive"))
        # Conservative keeps CPU QoS tied to memory pressure; off is off.
        self.assertFalse(tm.cpu_busy_next(True, 99.0, "conservative"))
        self.assertFalse(tm.cpu_busy_next(True, 99.0, "off"))
        self.assertEqual(tm.psi_some_avg10(
            "some avg10=37.50 avg60=1.00 avg300=0.10 total=9\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0"), 37.5)
        self.assertIsNone(tm.psi_some_avg10(""))
        self.assertIsNone(tm.psi_some_avg10(None))

        # Monitors showing workspace 2, and workspace 5 with special -98 open.
        active = [(2, 0), (5, -98)]
        self.assertTrue(tm.window_shown(2, False, active))
        self.assertTrue(tm.window_shown(5, False, active))
        self.assertTrue(tm.window_shown(-98, False, active), "open special workspace")
        self.assertFalse(tm.window_shown(3, False, active))
        self.assertFalse(tm.window_shown(-99, False, active), "closed special workspace")
        self.assertTrue(tm.window_shown(3, True, active), "pinned windows follow the monitor")
        # No monitor has a special workspace open: id 0 must not match "none".
        self.assertFalse(tm.window_shown(0, False, [(2, 0)]))

        # A leaf is on screen through its own window pid or its app's comm.
        desk = {"visible": {10}, "visible_comms": {"chrome"}}
        self.assertTrue(tm.app_visible(desk, [10, 11], ["foo"]))
        self.assertTrue(tm.app_visible(desk, [99], ["chrome"]))
        self.assertFalse(tm.app_visible(desk, [99], ["foo"]))

    def test_cpu_weights_go_where_the_group_meets_other_apps(self):
        # Weights only here: every target carries no clamp.
        plan = lambda t: {k: v[0] for k, v in tm.plan_cpu_weights(
            {k: (w, None) for k, w in t.items()}, "/u/app.slice").items()}
        # A direct child of app.slice is weighted in place.
        self.assertEqual(plan({"/u/app.slice/chrome.scope": 300, "/u/app.slice/x.service": None}),
                         {"/u/app.slice/chrome.scope": 300})
        # Agents three slices deep, all batch: one weight, on the top slice.
        self.assertEqual(plan({
            "/u/app.slice/app-t3.slice/agents.slice/a1.slice/x.scope": 25,
            "/u/app.slice/app-t3.slice/agents.slice/a1.slice/y.scope": 25,
            "/u/app.slice/app-t3.slice/agents.slice/a2.slice/z.scope": 25,
            "/u/app.slice/chrome.scope": None,
        }), {"/u/app.slice/app-t3.slice": 25})
        # A leaf left alone under the top slice: weigh the highest uniform slice below it.
        self.assertEqual(plan({
            "/u/app.slice/app-t3.slice/agents.slice/a1.slice/x.scope": 25,
            "/u/app.slice/app-t3.slice/agents.slice/a2.slice/z.scope": 25,
            "/u/app.slice/app-t3.slice/server.scope": None,
        }), {"/u/app.slice/app-t3.slice/agents.slice": 25})
        # Launcher apps share app-graphical.slice. The focused one is boosted
        # inside it, and the slice is boosted against the other top-level
        # apps; a napped sibling is demoted inside the slice only.
        self.assertEqual(plan({
            "/u/app.slice/app-graphical.slice/editor.scope": 300,
            "/u/app.slice/app-graphical.slice/ghostty.scope": None,
            "/u/app.slice/app-graphical.slice/idle.scope": 20,
            "/u/app.slice/chrome.scope": 20,
        }), {
            "/u/app.slice/app-graphical.slice": 300,
            "/u/app.slice/app-graphical.slice/editor.scope": 300,
            "/u/app.slice/app-graphical.slice/idle.scope": 20,
            "/u/app.slice/chrome.scope": 20,
        })
        # A slice of napped apps only is demoted as a whole (no controller needed).
        self.assertEqual(plan({
            "/u/app.slice/app-graphical.slice/a.scope": 20,
            "/u/app.slice/app-graphical.slice/b.scope": 20,
            "/u/app.slice/chrome.scope": 300,
        }), {"/u/app.slice/app-graphical.slice": 20, "/u/app.slice/chrome.scope": 300})
        # A sibling whose name merely starts the same is not "under" a slice.
        self.assertEqual(plan({"/u/app.slice/app-x.slice/a.scope": 20, "/u/app.slice/app-x.slice-b/c.scope": None}),
                         {"/u/app.slice/app-x.slice": 20})
        # Outside app.slice a leaf is weighted in place; nothing targets nothing.
        self.assertEqual(plan({"/u/background.slice/s.slice/b.scope": 25}),
                         {"/u/background.slice/s.slice/b.scope": 25})
        self.assertEqual(plan({"/u/app.slice/a.scope": None}), {})
        # The clamp travels with the weight: a slice is one target only
        # when its leaves agree on both.
        nap = (20, 46)
        self.assertEqual(tm.plan_cpu_weights({
            "/u/app.slice/s.slice/a.scope": nap,
            "/u/app.slice/s.slice/b.scope": nap,
            "/u/app.slice/t.slice/c.scope": nap,
            "/u/app.slice/t.slice/d.scope": (20, None),
        }, "/u/app.slice"), {
            "/u/app.slice/s.slice": nap,
            "/u/app.slice/t.slice/c.scope": nap,
            "/u/app.slice/t.slice/d.scope": (20, None),
        })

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
        swaps = ("Filename\tType\tSize\tUsed\tPriority\n"
                 "/dev/zram0\tpartition\t7864316\t1048576\t100\n"
                 "/swap/swapfile\tfile\t16777212\t0\t10\n")
        self.assertEqual(tm.zram_free_mb_from(swaps), (7864316 - 1048576) // 1024)
        self.assertEqual(tm.zram_free_mb_from("Filename\tType\tSize\tUsed\tPriority\n/swap/swapfile\tfile\t16777212\t0\t10\n"), 0)

    def test_governor_rollback_persistence_and_restore_retention(self):
        root = tm.user_root()
        slice_rel = root + "/app.slice/app-graphical.slice"
        rel = slice_rel + "/app-test.scope"
        disk = {}
        live_weight = {rel: 100}
        live_uclamp = {rel: "max"}
        live_high = {rel: 256 * tm.MIB}
        live_ctrl = {slice_rel: "memory pids"}
        writes = []
        persist_ok = [False]
        restore_ok = [False]

        def fake_gov_state():
            return dict(disk)

        def fake_gov_write(v):
            if not persist_ok[0]:
                return False
            disk.clear()
            disk.update(v)
            return True

        def fake_cg_int(r, name):
            if name == "cpu.weight":
                return live_weight.get(r)
            if name == "memory.high":
                return live_high.get(r)
            return None

        def fake_read_trim(path):
            if path == tm.CGROOT + rel + "/cpu.uclamp.max":
                return live_uclamp.get(rel)
            if path == tm.CGROOT + slice_rel + "/cgroup.controllers":
                return "cpu memory pids"
            if path == tm.CGROOT + slice_rel + "/cgroup.subtree_control":
                return live_ctrl.get(slice_rel)
            return None

        def fake_cg_write(r, name, val):
            writes.append((r, name, val))
            is_restore = (name == "cpu.weight" and val == "100") or \
                         (name == "cpu.uclamp.max" and val == "max") or \
                         (name == "memory.high" and val == "max") or \
                         (name == "cgroup.subtree_control" and val == "-cpu")
            if is_restore and not restore_ok[0]:
                return False
            if name == "cpu.weight":
                live_weight[r] = int(val)
            elif name == "cpu.uclamp.max":
                live_uclamp[r] = val
            elif name == "memory.high":
                live_high[r] = None if val == "max" else int(val)
            elif name == "cgroup.subtree_control":
                live_ctrl[r] = "cpu memory pids" if val == "+cpu" else "memory pids"
            return True

        with patch.object(tm, "gov_state", fake_gov_state), \
             patch.object(tm, "gov_write_state", fake_gov_write), \
             patch.object(tm, "cg_int", fake_cg_int), \
             patch.object(tm, "read_trim", fake_read_trim), \
             patch.object(tm, "cg_write", fake_cg_write), \
             patch.object(tm, "children_cpu_default", lambda r: True), \
             patch.object(tm, "marker_units", lambda: []):
            gov = tm.Governor()

            # 1. When persisting rollback state fails, refuse to apply any CPU limit or controller.
            self.assertFalse(gov._enable_cpu_controller(slice_rel))
            self.assertIsNone(gov._apply_cpu_weight(rel, 20))
            self.assertIsNone(gov._apply_uclamp_max(rel, 50))
            self.assertEqual(writes, [])
            self.assertEqual(live_weight[rel], 100)
            self.assertEqual(live_uclamp[rel], "max")
            self.assertEqual(live_ctrl[slice_rel], "memory pids")
            self.assertEqual(gov.saved_cpu, {})
            self.assertEqual(gov.saved_uclamp, {})
            self.assertEqual(gov.saved_ctrl, set())

            # 2. Once persistence succeeds, limits apply and rollback state is recorded.
            persist_ok[0] = True
            self.assertTrue(gov._enable_cpu_controller(slice_rel))
            self.assertEqual(gov._apply_cpu_weight(rel, 20), 20)
            self.assertEqual(gov._apply_uclamp_max(rel, 50), 50)
            self.assertEqual(live_weight[rel], 20)
            self.assertEqual(live_uclamp[rel], "50.00")
            self.assertIn(rel, disk["saved_cpu"])
            self.assertIn(rel, disk["saved_uclamp"])
            self.assertIn(slice_rel, disk["saved_ctrl"])

            # 3. Failed restore in apply_*(None) retains ownership in memory and on disk.
            restore_ok[0] = False
            gov._apply_cpu_weight(rel, None)
            gov._apply_uclamp_max(rel, None)
            self.assertIn(rel, gov.saved_cpu)
            self.assertIn(rel, gov.saved_uclamp)
            self.assertIn(rel, disk["saved_cpu"])
            self.assertIn(rel, disk["saved_uclamp"])

            # 4. Failed restore in governor_release() retains ownership for every failed knob.
            disk["saved"] = {rel: {"orig": "max", "wrote": 256 * tm.MIB}}
            self.assertEqual(tm.governor_release(), 0)
            self.assertIn(rel, disk["saved"])
            self.assertIn(rel, disk["saved_cpu"])
            self.assertIn(rel, disk["saved_uclamp"])
            self.assertIn(slice_rel, disk["saved_ctrl"])

            # 5. A restarted Governor inherits unrestored ownership instead of wiping it.
            gov2 = tm.Governor()
            self.assertIn(rel, gov2.saved)
            self.assertIn(rel, gov2.saved_cpu)
            self.assertIn(rel, gov2.saved_uclamp)
            self.assertIn(slice_rel, gov2.saved_ctrl)

            # 6. Once restoration succeeds, every knob restores and ownership clears cleanly.
            restore_ok[0] = True
            self.assertEqual(tm.governor_release(), 4)
            self.assertEqual(live_weight[rel], 100)
            self.assertEqual(live_uclamp[rel], "max")
            self.assertIsNone(live_high[rel])
            self.assertEqual(live_ctrl[slice_rel], "memory pids")
            self.assertEqual(disk["saved"], {})
            self.assertEqual(disk["saved_cpu"], {})
            self.assertEqual(disk["saved_uclamp"], {})
            self.assertEqual(disk["saved_ctrl"], [])

    def test_gpu_parsers_agx_aurora_nvidia_amd(self):
        agx = ("busy_ns 4771720778894\njobs 38215202\npstate 7\npower_mw 944\n"
               "util1 75\nutil2 75\nutil3 0\nutil4 75\n"
               "temperature_raw 5858\ntemperature_scale 2\nrequested_frequency_hz 1338000000\n")
        st = tm.parse_agx_stats(agx)
        self.assertEqual(st["jobs"], 38215202)
        self.assertEqual(st["pstate"], 7)
        self.assertEqual(st["util_max"], 75.0)
        self.assertEqual(st["clock_mhz"], 1338)
        self.assertEqual(st["temp_c"], 45.8)
        self.assertEqual(tm.parse_agx_stats("temperature_raw 2824\ntemperature_scale 1\n")["temp_c"], 44.1)
        mm = tm.parse_agx_mem("user_resident 2942783416\nkernel_resident 13402112\nlimit 10803564544\n")
        self.assertEqual((mm["user_resident"] + mm["kernel_resident"]) // tm.MIB, 2819)
        self.assertEqual(tm._apple_gpu_name("apple,agx-t6020\x00apple,agx-g14x"), "Apple M2 Pro GPU")

        fd = ("pos:\t0\ndrm-driver:\taurora\ndrm-client-id:\t17\n"
              "drm-engine-vertex:\t724526118842 ns\ndrm-engine-fragment:\t6742127190332 ns\n"
              "drm-engine-compute:\t932085489 ns\ndrm-resident-system:\t871271944\n")
        p = tm.parse_drm_fdinfo_full(fd)
        self.assertEqual(p["driver"], "aurora")
        self.assertEqual(p["resident_bytes"], 871271944)
        self.assertEqual(p["engines_ns"]["Fragment"], 6742127190332)
        self.assertEqual(p["engines_ns"]["Vertex"], 724526118842)

        csv = ("0, GPU-a, NVIDIA GeForce RTX 3070 Ti, 36, 12, 6792, 8192, 58.72, 87.50, 290.00, 1770, 2100, 59, P2\n"
               "1, GPU-b, NVIDIA GeForce RTX 3080 Ti, 15, 4, 4057, 12288, 59.19, 52.48, 400.00, 210, 2100, 61, P2\n")
        gpus = tm.parse_nvidia_gpus_csv(csv)
        self.assertEqual(len(gpus), 2)
        self.assertEqual(gpus[0]["mem_used_mb"], 6792)
        self.assertEqual(gpus[1]["power_limit_w"], 400.0)

        pmon = ("# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n"
                "    0 1846783 C 34 11 - - - - 4430 0 python\n"
                "    1 1723 G 2 0 - - - - 210 0 Hyprland\n")
        procs = tm.parse_nvidia_pmon(pmon)
        self.assertEqual(len(procs), 2)
        self.assertEqual(procs[0]["gpu_pct"], 34.0)
        self.assertEqual(procs[0]["mem_mb"], 4430)
        self.assertEqual(tm.parse_pp_dpm_sclk("0: 500Mhz \n1: 1800Mhz *\n2: 2450Mhz \n"), (1800, 2450))

    def test_v05_browser_electron_policy_aimd_holt_and_rules(self):
        st = tm.parse_memory_stat(
            "anon 2147483648\ninactive_anon 1073741824\nactive_anon 1073741824\n"
            "file 536870912\ninactive_file 268435456\n"
            "workingset_refault_anon 12\nworkingset_restore_anon 3\n"
            "pgscan_proactive 500\npgsteal_proactive 420\n"
        )
        self.assertEqual(st["inactive_anon"], 1024 * tm.MIB)
        self.assertEqual(st["inactive_file"], 256 * tm.MIB)
        self.assertTrue(tm.is_browser_or_electron(["chrome"], "app.scope"))
        self.assertTrue(tm.is_browser_or_electron(["t3code"], "app.scope"))
        self.assertFalse(tm.is_browser_or_electron(["rustc"], "build.scope"))

        p16 = tm.MemProfile.for_total_mb(16384)
        # Bug W3 fix: visible unfocused app on monitor 2 is spared at Elevated.
        sq, rp = tm.gov_policy_v2("interactive", "elevated", False, True, False, None, 512 * tm.MIB, p16)
        self.assertFalse(sq)
        self.assertIsNone(rp)
        # Focused Browser/Electron with large cold inactive_anon gets gentle cold-tab reclaim.
        sq, rp = tm.gov_policy_v2("foreground", "elevated", True, True, True, None, 512 * tm.MIB, p16)
        self.assertFalse(sq)
        self.assertIsNotNone(rp)
        self.assertTrue(rp["gentle"])
        # "pin" rule vetoes reclaim & squeeze even at Critical.
        sq, rp = tm.gov_policy_v2("batch", "critical", False, False, False, "pin", 2048 * tm.MIB, p16)
        self.assertEqual((sq, rp), (False, None))
        # "eager" rule allows reclaiming visible unfocused app with <= 15s delay.
        _, rp = tm.gov_policy_v2("interactive", "elevated", False, True, False, "eager", 512 * tm.MIB, p16)
        self.assertIsNotNone(rp)
        self.assertLessEqual(rp["min_idle_s"], 15)

        # AIMD compressibility cooldown + Holt early escalation.
        ls = tm.ScopeLoopState()
        ls.on_reclaim_result(st, st, (0, 0), (16 * tm.MIB, 15 * tm.MIB), 16 * tm.MIB, 100.0)
        self.assertGreater(ls.incomp_until, 100.0)
        holt = tm.HoltTracker()
        holt.sample(1.0, 16384, 3400, 0, 0)
        holt.sample(2.0, 16384, 3000, 100_000, 20_000)
        holt.sample(3.0, 16384, 2600, 250_000, 50_000)
        holt.sample(4.0, 16384, 2200, 400_000, 80_000)
        self.assertIsNotNone(holt.predictive_level(p16))
        self.assertEqual(holt.stall_ms_5m(), (400, 80))

        # memRules validation & timerslack ownership rollback.
        clean = tm.validate_mem_rules({"chrome": "eager", "obsidian": "pin", "bash": "pin", "x": "bad"})
        self.assertEqual(clean, {"chrome": "eager", "obsidian": "pin"})
        self.assertEqual(tm.parse_zram_mm_stat("100 50 60 0 60"), (100, 50, 60))
        slacks = {(200, 201): tm.TIMERSLACK_NAPPED_NS, (200, 202): tm.TIMERSLACK_NAPPED_NS}
        starts = {(200, 201): 1000, (200, 202): 9999}
        n, rem = tm._release_timerslack_tids_with(
            {"200:201:1000": (50000, tm.TIMERSLACK_NAPPED_NS), "200:202:2000": (50000, tm.TIMERSLACK_NAPPED_NS)},
            lambda p, t: starts.get((p, t)),
            lambda p, t: slacks.get((p, t)),
            lambda p, t, v: slacks.__setitem__((p, t), v) or True,
        )
        self.assertEqual(n, 1)
        self.assertEqual(rem, {})
        self.assertEqual(slacks[(200, 201)], 50000)
        self.assertEqual(slacks[(200, 202)], tm.TIMERSLACK_NAPPED_NS)


if __name__ == "__main__":
    unittest.main()
