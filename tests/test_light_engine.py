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
            if clock[0] >= 84:
                handler[0]()

        def mem():
            critical = clock[0] < 6 or 40 <= clock[0] < 48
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
        self.assertGreaterEqual(resumes[0], 36)
        self.assertGreaterEqual(resumes[1], 78)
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
        self.assertFalse(r.ready(29.5, True))
        self.assertFalse(r.ready(30, False))
        self.assertFalse(r.ready(31, True))
        self.assertFalse(r.ready(60.5, True))
        self.assertTrue(r.ready(61, True))
        self.assertFalse(r.ready(61.5, True))
        self.assertTrue(r.ready(91, True))
        self.assertFalse(r.ready(92, False))
        self.assertEqual(tm.pick_resume_index([962, 587, 285], 2000, 1538, 16384), 2)
        self.assertIsNone(tm.pick_resume_index([962, 285], 1700, 1538, 16384))
        self.assertEqual(tm.pick_resume_index([6000], 6000, 1538, 16384), 0)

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
        self.assertEqual(tm.parse_refault_file(
            "workingset_refault_file 100\nworkingset_restore_file 42\n"), 100)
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
        # Conservative, off, swappiness > 10, unreadable swappiness, or < 1 GiB swap never run it.
        self.assertFalse(G(False, 50.0, "conservative", 1, 4096))
        self.assertFalse(G(False, 50.0, "off", 1, 4096))
        self.assertFalse(G(False, 50.0, "auto", 100, 4096))
        self.assertFalse(G(True, 50.0, "auto", -1, 4096))
        self.assertFalse(G(True, 50.0, "auto", None, 4096))
        self.assertFalse(G(True, 50.0, "auto", 1, 512))
        self.assertTrue(tm._is_audio_thread_comm("AudioThread"))
        self.assertTrue(tm._is_audio_thread_comm("pw-data-loop"))
        self.assertTrue(tm._is_audio_thread_comm("WebRTC_Worker"))
        self.assertTrue(tm._is_audio_thread_comm("CubebUtils"))
        self.assertFalse(tm._is_audio_thread_comm("Chrome_IOThread"))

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

    def test_smaps_rollup_pss_and_gpu_dedup(self):
        rollup = (
            "00010000-fffff6734000 ---p 00000000 00:00 0                              [rollup]\n"
            "Rss:              104400 kB\n"
            "Pss:               59894 kB\n"
            "Pss_Dirty:         41912 kB\n"
            "Pss_Anon:          42672 kB\n"
            "Pss_File:          16846 kB\n"
            "Pss_Shmem:           376 kB\n"
        )
        self.assertEqual(tm.parse_smaps_rollup_pss_kb(rollup), 59894)
        self.assertIsNone(tm.parse_smaps_rollup_pss_kb(""))
        self.assertIsNone(tm.parse_smaps_rollup_pss_kb("Pss_Dirty:\t41912 kB\n"))

        status = (
            "Name:\tchrome\nVmRSS:\t487968 kB\nRssAnon:\t42736 kB\n"
            "RssFile:\t61152 kB\nRssShmem:\t384080 kB\nVmSwap:\t71504 kB\n"
        )
        self.assertEqual(tm.parse_status_kb(status), (487968, 71504, 384080))
        self.assertEqual(tm.parse_status_kb("VmRSS:\t1200 kB\nVmSwap:\t0 kB\n"), (1200, 0, 0))

        drm_kb = 446 * 1024
        procs = [
            (132 * 1024, 191 * 1024, 1024),
            (497 * 1024, 559 * 1024, 8 * 1024),
            (58 * 1024, 476 * 1024, 375 * 1024),
        ]
        self.assertEqual(tm.family_mem_kb_from(procs, drm_kb), (132 + 497 + 58) * 1024)

        self.assertEqual(tm.family_mem_kb_from([(None, 476 * 1024, 375 * 1024)], drm_kb), (476 - 375) * 1024)
        self.assertEqual(tm.family_mem_kb_from([(None, 500 * 1024, 300 * 1024)], 100 * 1024), 400 * 1024)

        per_pid = tm.drm_clients_to_per_pid([
            (100, "aurora:266", 400 * 1024),
            (101, "aurora:266", 420 * 1024),
            (102, "aurora:267", 50 * 1024),
        ])
        self.assertEqual(per_pid, {100: 420 * 1024, 102: 50 * 1024})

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

    def test_v06_perf_lab_prefs_and_defaults(self):
        for key in ("govIoQos", "govTimerslack", "govFrameGuard", "govFocusBoost"):
            self.assertEqual(tm.PREF_KEYS.get(key), "bool")
            self.assertIs(tm.pref_value("bool", "true"), True)
            self.assertIs(tm.pref_value("bool", "false"), False)
            self.assertIs(tm.pref_value("bool", "1"), True)
            self.assertIs(tm.pref_value("bool", "0"), False)
            self.assertIsNone(tm.pref_value("bool", "maybe"))
        # Clean prefs.json -> defaults: govIoQos=True, govTimerslack=True, govFrameGuard=False, govFocusBoost=False.
        tm.state_dir().remove(tm.PREFS)
        self.assertTrue(tm.pref_num("govIoQos", 1.0) > 0.0)
        self.assertTrue(tm.pref_num("govTimerslack", 1.0) > 0.0)
        self.assertFalse(tm.pref_num("govFrameGuard", 0.0) > 0.0)
        self.assertFalse(tm.pref_num("govFocusBoost", 0.0) > 0.0)
        # Round-trip through cmd_pref + read_prefs.
        tm.cmd_pref("govIoQos", "0")
        tm.cmd_pref("govTimerslack", "false")
        tm.cmd_pref("govFrameGuard", "true")
        tm.cmd_pref("govFocusBoost", "1")
        prefs = tm.read_prefs()
        self.assertIs(prefs["govIoQos"], False)
        self.assertIs(prefs["govTimerslack"], False)
        self.assertIs(prefs["govFrameGuard"], True)
        self.assertIs(prefs["govFocusBoost"], True)
        tm.state_dir().remove(tm.PREFS)

    def test_v06_io_stat_pressure_mounts_and_policy_parsers(self):
        # io.stat multi-device parsing
        io_stat = (
            "259:0 rbytes=1048576 wbytes=2097152 rios=10 wios=20 dbytes=0 dios=0\n"
            "8:0 rbytes=524288 wbytes=524288 rios=4 wios=4\n"
        )
        self.assertEqual(tm.parse_io_stat(io_stat), 4 * tm.MIB)
        self.assertIsNone(tm.parse_io_stat(""))
        self.assertIsNone(tm.parse_io_stat("garbage\n"))

        # /proc/<pid>/io parsing (uses read_bytes + write_bytes, ignores rchar/wchar)
        proc_io = (
            "rchar: 999999999\nwchar: 888888888\n"
            "syscr: 100\nsyscw: 200\n"
            "read_bytes: 2097152\nwrite_bytes: 3145728\ncancelled_write_bytes: 0\n"
        )
        self.assertEqual(tm.parse_proc_io(proc_io), 5 * tm.MIB)
        self.assertIsNone(tm.parse_proc_io("rchar: 123\n"))

        # /proc/pressure/io parsing via io_psi_some()
        with patch.object(tm, "read_trim", return_value="some avg10=3.456 avg60=1.20 avg300=0.40 total=99\n"):
            self.assertAlmostEqual(tm.io_psi_some(), 3.456, places=3)
        with patch.object(tm, "read_trim", return_value=None):
            self.assertEqual(tm.io_psi_some(), 0.0)

        # io_delegated detection
        with patch.object(tm, "read_trim", return_value="cpuset cpu io memory pids"):
            self.assertTrue(tm.io_delegated())
        with patch.object(tm, "read_trim", return_value="cpu memory pids"):
            self.assertFalse(tm.io_delegated())

        # btrfs_root detection
        self.assertTrue(tm.parse_btrfs_root(
            "rootfs / rootfs rw 0 0\n/dev/nvme0n1p2 / btrfs rw,relatime 0 0\n"))
        self.assertFalse(tm.parse_btrfs_root(
            "/dev/nvme0n1p2 / ext4 rw,relatime 0 0\n/dev/nvme0n1p3 /home btrfs rw 0 0\n"))
        self.assertFalse(tm.parse_btrfs_root(""))

        # Disk rate & io_qos_should_idle policy
        self.assertAlmostEqual(tm.io_rate_mb_s(0, 8 * tm.MIB, 2.0), 4.0)
        self.assertEqual(tm.io_rate_mb_s(100, 50, 2.0), 0.0)
        self.assertEqual(tm.io_rate_mb_s(0, 100, 0.0), 0.0)
        # Focused / visible interactive / protected / exempt are never throttled.
        self.assertIsNone(tm.io_qos_should_idle("foreground", "critical", True, True, False, 50.0, 20.0))
        self.assertIsNone(tm.io_qos_should_idle("interactive", "critical", False, True, False, 50.0, 20.0))
        self.assertIsNone(tm.io_qos_should_idle("protected", "critical", False, False, False, 50.0, 20.0))
        self.assertIsNone(tm.io_qos_should_idle("batch", "critical", False, False, True, 50.0, 20.0))
        # Background scope hammering >= 4 MB/s triggers even at calm + 0 PSI.
        self.assertIsNotNone(tm.io_qos_should_idle("interactive", "calm", False, False, False, 4.0, 0.0))
        self.assertIsNone(tm.io_qos_should_idle("interactive", "calm", False, False, False, 3.9, 0.0))
        # IO PSI >= 2.0 or level != calm triggers background/idle scopes.
        self.assertIsNotNone(tm.io_qos_should_idle("batch", "calm", False, False, False, 0.0, 2.0))
        self.assertIsNotNone(tm.io_qos_should_idle("helper", "elevated", False, False, False, 0.0, 0.0))

    def test_v06_io_qos_apply_focus_restore_and_release(self):
        root = tm.user_root()
        rel = root + "/app.slice/app-indexer.scope"
        disk = {}
        live_io_prio = {rel: "no-change"}
        # Include 35 own-UID PIDs + 1 non-owned PID to verify 32-PID cap & own-UID guard.
        own_pids = list(range(5000, 5035))
        other_pid = 6000
        live_ioprio = {p: 0 for p in own_pids + [other_pid]}
        live_starts = {p: 10000 + p for p in own_pids + [other_pid]}

        def fake_read_trim(path, *a):
            if path == tm.CGROOT + rel + "/io.prio.class":
                return live_io_prio.get(rel)
            if path == tm.CGROOT + root + "/cgroup.controllers":
                return "cpu io memory pids"
            if path == "/proc/mounts":
                return "/dev/nvme0n1p2 / btrfs rw 0 0\n"
            return None

        def fake_cg_write(r, name, val):
            if name == "io.prio.class":
                live_io_prio[r] = val
                return True
            return False

        def fake_ioprio_set(pid, val):
            live_ioprio[pid] = val
            return True

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "read_trim", side_effect=fake_read_trim))
            stack.enter_context(patch.object(tm, "cg_write", side_effect=fake_cg_write))
            stack.enter_context(patch.object(tm, "owned_by_us", side_effect=lambda p: p != other_pid))
            stack.enter_context(patch.object(tm, "start_time", side_effect=lambda p: live_starts.get(p)))
            stack.enter_context(patch.object(tm, "ioprio_get", side_effect=lambda p: live_ioprio.get(p)))
            stack.enter_context(patch.object(tm, "ioprio_set", side_effect=fake_ioprio_set))
            stack.enter_context(patch.object(tm, "proc_cgroup", return_value=(rel, "app-indexer.scope")))
            stack.enter_context(patch.object(tm, "unit_procs", return_value=[other_pid] + own_pids))
            stack.enter_context(patch.object(tm, "comm", return_value="indexer"))
            stack.enter_context(patch.object(tm, "read_scope_stat", return_value={"active_anon": 0}))
            stack.enter_context(patch.object(tm, "cg_int", return_value=None))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

            gov = tm.Governor()
            self.assertTrue(gov.io_delegated)
            self.assertTrue(gov.btrfs_root)

            # Apply IO QoS to hammering background scope.
            gov._apply_io_qos({rel: ("indexer", [other_pid] + own_pids, 12.4, "12.4 MB/s")})
            self.assertEqual(live_io_prio[rel], "idle")
            self.assertEqual(gov.saved_io_prio[rel], ("no-change", "idle"))
            # Up to 32 own-UID PIDs throttled, other-UID PID untouched.
            self.assertEqual(len(gov.saved_ioprio_pids), 32)
            self.assertEqual(live_ioprio[other_pid], 0)
            self.assertEqual(live_ioprio[5000], tm.IOPRIO_CLASS_IDLE)
            self.assertEqual(live_ioprio[5031], tm.IOPRIO_CLASS_IDLE)
            self.assertEqual(live_ioprio[5032], 0)
            self.assertEqual(gov._io_qos_count(), 1)
            self.assertTrue(any(e["kind"] == "io_idle" and e["app"] == "indexer" for e in gov.events))

            # Immediate restore on focus.
            gov.on_focus(5000)
            self.assertEqual(live_io_prio[rel], "no-change")
            self.assertEqual(gov.saved_io_prio, {})
            self.assertEqual(gov.saved_ioprio_pids, {})
            self.assertEqual(live_ioprio[5000], 0)
            self.assertEqual(gov._io_qos_count(), 0)

            # Re-apply, then verify governor_release() restores all persisted entries
            # while skipping recycled PIDs.
            gov._apply_io_qos({rel: ("indexer", [5000, 5001], 8.0, "8.0 MB/s")})
            self.assertEqual(live_io_prio[rel], "idle")
            self.assertEqual(live_ioprio[5000], tm.IOPRIO_CLASS_IDLE)
            self.assertEqual(live_ioprio[5001], tm.IOPRIO_CLASS_IDLE)
            # Simulate PID 5001 recycled (different start time) -> must not be touched.
            live_starts[5001] = 999999
            restored = tm.governor_release()
            self.assertEqual(restored, 2)  # 1 cgroup io.prio.class + 1 valid PID (5000)
            self.assertEqual(live_io_prio[rel], "no-change")
            self.assertEqual(live_ioprio[5000], 0)
            self.assertEqual(live_ioprio[5001], tm.IOPRIO_CLASS_IDLE)
            self.assertEqual(disk["saved_io_prio"], {})
            self.assertEqual(disk["saved_ioprio_pids"], {})

        # Real rootless ioprio_get / ioprio_set round-trip on a child process.
        child = subprocess.Popen(["/usr/bin/sleep", "30"])
        try:
            orig = tm.ioprio_get(child.pid)
            self.assertIsNotNone(orig)
            self.assertTrue(tm.ioprio_set(child.pid, tm.IOPRIO_CLASS_IDLE))
            self.assertEqual(tm.ioprio_get(child.pid), tm.IOPRIO_CLASS_IDLE)
            self.assertTrue(tm.ioprio_set(child.pid, orig))
            self.assertEqual(tm.ioprio_get(child.pid), orig)
        finally:
            child.kill()
            child.wait()

    def test_v06_timerslack_toggle_off_restores_immediately(self):
        disk = {}
        slacks = {(300, 300): 50_000}
        starts = {(300, 300): 7777}
        prefs = {"govTimerslack": True, "govIoQos": False, "govAppNap": True}

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "read_prefs", side_effect=lambda: dict(prefs)))
            stack.enter_context(patch.object(tm, "_thread_start_time", side_effect=lambda p, t: starts.get((p, t))))
            stack.enter_context(patch.object(tm, "_read_timerslack_ns", side_effect=lambda p, t: slacks.get((p, t))))
            stack.enter_context(patch.object(tm, "_write_timerslack_ns", side_effect=lambda p, t, v: slacks.__setitem__((p, t), v) or True))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm, "vm_swappiness", return_value=60))
            stack.enter_context(patch.object(tm, "zram_stats", return_value=(0, 0)))
            stack.enter_context(patch.object(tm, "swap_free_mb", return_value=0))
            stack.enter_context(patch.object(tm, "refault_file_pages", return_value=None))
            stack.enter_context(patch.object(tm, "cpu_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "io_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "cpu_topology", return_value=None))
            stack.enter_context(patch.object(tm, "sched_ext_active", return_value=False))
            stack.enter_context(patch.object(tm, "focused_pid", return_value=None))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

            gov = tm.Governor()
            gov._apply_timerslack({300: tm.TIMERSLACK_NAPPED_NS})
            self.assertEqual(slacks[(300, 300)], tm.TIMERSLACK_NAPPED_NS)
            self.assertIn("300:300:7777", gov.saved_timerslack_tids)

            # Toggle govTimerslack OFF -> tick() restores immediately even in calm.
            prefs["govTimerslack"] = False
            gov.tick(60.0, 0.0)
            self.assertEqual(slacks[(300, 300)], 50_000)
            self.assertEqual(gov.saved_timerslack_tids, {})
            self.assertEqual(disk["timerslack_count"], 0)

    def test_v06_frame_guard_state_transitions_and_restore(self):
        disk = {}
        hypr_opts = {
            "render:direct_scanout": "0",
            "decoration:blur:enabled": "1",
            "decoration:shadow:enabled": "1",
        }

        def fake_get_opt(opt):
            return hypr_opts.get(opt)

        def fake_kw(opt, val):
            if opt in hypr_opts:
                hypr_opts[opt] = str(val)
                return True
            return False

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "hypr_get_option_str", side_effect=fake_get_opt))
            stack.enter_context(patch.object(tm, "hypr_keyword", side_effect=fake_kw))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

            gov = tm.Governor()
            # 1. ON + calm: enables direct_scanout, keeps blur/shadow intact.
            gov._update_frame_guard(True, False, 100.0)
            self.assertEqual(hypr_opts["render:direct_scanout"], "1")
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "1")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "1")
            self.assertFalse(gov.frame_guard_active)

            # 2. Under load (io_psi >= 5.0 / cpu_busy / level != calm): disables blur & shadow, emits event.
            gov.io_psi_some10 = 6.2
            gov._update_frame_guard(True, True, 102.0)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "0")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "0")
            self.assertTrue(gov.frame_guard_active)
            fg_events = [e for e in gov.events if e["kind"] == "frame_guard"]
            self.assertEqual(len(fg_events), 1)

            # 3. Calm for 9s: blur/shadow remain off.
            gov._update_frame_guard(True, False, 110.0)
            gov._update_frame_guard(True, False, 119.0)
            self.assertTrue(gov.frame_guard_active)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "0")

            # 4. Calm for 10s: blur & shadow restored, direct_scanout stays 1 while toggle ON.
            gov._update_frame_guard(True, False, 120.0)
            self.assertFalse(gov.frame_guard_active)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "1")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "1")
            self.assertEqual(hypr_opts["render:direct_scanout"], "1")

            # 5. Toggle OFF: restores ALL saved_hypr_opts including direct_scanout.
            gov._update_frame_guard(False, False, 122.0)
            self.assertEqual(hypr_opts["render:direct_scanout"], "0")
            self.assertEqual(gov.saved_hypr_opts, {})

            # 6. Crash / release_all restores all persisted hypr opts.
            gov._update_frame_guard(True, True, 130.0)
            self.assertEqual(hypr_opts["render:direct_scanout"], "1")
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "0")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "0")
            restored = tm.governor_release()
            self.assertEqual(restored, 3)
            self.assertEqual(hypr_opts, {
                "render:direct_scanout": "0",
                "decoration:blur:enabled": "1",
                "decoration:shadow:enabled": "1",
            })
            self.assertEqual(disk["saved_hypr_opts"], {})
            self.assertIs(disk["frame_guard_active"], False)

    def test_v06_focus_boost_weight_power_profile_and_battery_guard(self):
        # 1. Focused scope cpu.weight = 500 vs 300.
        p = tm.MemProfile.for_total_mb(16 * 1024)
        focused = tm.qos_facts(True, True, False, 0)
        self.assertEqual(tm.gov_qos_policy("foreground", "elevated", False, focused, p, "auto", 46, False), (300, None))
        self.assertEqual(tm.gov_qos_policy("foreground", "elevated", False, focused, p, "auto", 46, True), (500, None))
        self.assertEqual(tm.gov_qos_policy("foreground", "calm", True, focused, p, "auto", 46, True), (500, None))
        self.assertEqual(tm.gov_qos_policy("foreground", "calm", False, focused, p, "auto", 46, True), tm.QOS_NONE)

        # 2. Pure battery-safety guard (parity with Rust on_ac_from) + sysfs check.
        self.assertTrue(tm.is_ac_power_from([("Mains", "System", "1"), ("Battery", "System", None)]))
        self.assertFalse(tm.is_ac_power_from([("Mains", "System", "0"), ("Battery", "System", None)]))
        self.assertFalse(tm.is_ac_power_from([("Battery", "System", "1")]))
        # Peripheral USB/HID battery or Device-scoped supply must not fake AC on a laptop.
        self.assertFalse(tm.is_ac_power_from([("USB", "Device", "1"), ("Battery", "System", None)]))
        # Desktop with no system Battery counts as AC.
        self.assertTrue(tm.is_ac_power_from([]))
        self.assertTrue(tm.is_ac_power_from([("Battery", "Device", None)]))
        with tempfile.TemporaryDirectory() as psu:
            os.mkdir(os.path.join(psu, "BAT0"))
            with open(os.path.join(psu, "BAT0", "type"), "w") as f:
                f.write("Battery\n")
            os.mkdir(os.path.join(psu, "AC"))
            with open(os.path.join(psu, "AC", "type"), "w") as f:
                f.write("Mains\n")
            with open(os.path.join(psu, "AC", "online"), "w") as f:
                f.write("0\n")
            self.assertFalse(tm.is_ac_power(psu))
            with open(os.path.join(psu, "AC", "online"), "w") as f:
                f.write("1\n")
            self.assertTrue(tm.is_ac_power(psu))

        # 3. Power profile transitions: battery safety, AC+cpu_busy, power-saver respect, 30s recheck, 15s restore, release.
        disk = {}
        pp = ["balanced"]
        on_ac = [False]
        get_calls = [0]

        def fake_pp_get():
            get_calls[0] += 1
            return pp[0]

        def fake_pp_set(val):
            pp[0] = val
            return True

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "is_ac_power", side_effect=lambda: on_ac[0]))
            stack.enter_context(patch.object(tm, "power_profile_get", side_effect=fake_pp_get))
            stack.enter_context(patch.object(tm, "power_profile_set", side_effect=fake_pp_set))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

            gov = tm.Governor()
            # On battery + cpu_busy: MUST NOT switch to performance.
            gov._update_focus_boost(True, True, 100.0)
            self.assertEqual(pp[0], "balanced")
            self.assertFalse(gov.focus_boost_active)

            # On AC + cpu_busy + user chose power-saver: MUST NOT override.
            on_ac[0] = True
            pp[0] = "power-saver"
            gov._update_focus_boost(True, True, 102.0)
            self.assertEqual(pp[0], "power-saver")
            self.assertFalse(gov.focus_boost_active)
            calls_after_check = get_calls[0]

            # Recheck rate-limited (30s): 2s later MUST NOT spawn powerprofilesctl get.
            pp[0] = "balanced"
            gov._update_focus_boost(True, True, 104.0)
            self.assertEqual(get_calls[0], calls_after_check)
            self.assertFalse(gov.focus_boost_active)

            # After POWER_RECHECK_S (30s): queries again, switches to performance, and does not re-query while held.
            gov._update_focus_boost(True, True, 132.0)
            self.assertEqual(pp[0], "performance")
            self.assertTrue(gov.focus_boost_active)
            self.assertTrue(any(e["kind"] == "focus_boost" for e in gov.events))
            calls_while_boosted = get_calls[0]
            gov._update_focus_boost(True, True, 134.0)
            self.assertEqual(get_calls[0], calls_while_boosted)

            # Calm for 14s on AC: stays in performance.
            gov._update_focus_boost(True, False, 140.0)
            gov._update_focus_boost(True, False, 154.0)
            self.assertEqual(pp[0], "performance")
            self.assertTrue(gov.focus_boost_active)

            # Calm for 15s on AC: restores balanced.
            gov._update_focus_boost(True, False, 155.0)
            self.assertEqual(pp[0], "balanced")
            self.assertFalse(gov.focus_boost_active)
            self.assertIsNone(gov.saved_power_profile)

            # Boost again, then unplug AC (battery): restores balanced IMMEDIATELY.
            gov._update_focus_boost(True, True, 160.0)
            self.assertEqual(pp[0], "performance")
            on_ac[0] = False
            gov._update_focus_boost(True, True, 161.0)
            self.assertEqual(pp[0], "balanced")
            self.assertFalse(gov.focus_boost_active)

            # Boost again, then toggle OFF: restores balanced immediately.
            on_ac[0] = True
            gov._update_focus_boost(True, True, 170.0)
            self.assertEqual(pp[0], "performance")
            gov._update_focus_boost(False, True, 171.0)
            self.assertEqual(pp[0], "balanced")
            self.assertFalse(gov.focus_boost_active)

            # Boost again, then governor_release() restores balanced from governor.json.
            gov._update_focus_boost(True, True, 150.0)
            self.assertEqual(pp[0], "performance")
            self.assertEqual(tm.governor_release(), 1)
            self.assertEqual(pp[0], "balanced")
            self.assertIsNone(disk["saved_power_profile"])
            self.assertIs(disk["focus_boost_active"], False)

    def test_v06_governor_status_schema_and_sanitization(self):
        disk = {}
        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

            gov = tm.Governor()
            gov.io_psi_some10 = 4.567
            gov.io_idle_scopes = {"/a", "/b"}
            gov.frame_guard_active = True
            gov.focus_boost_active = True
            gov.io_delegated = True
            gov.btrfs_root = True
            gov.write_status([])
            st = tm.governor_status()
            self.assertEqual(st["io_qos_count"], 2)
            self.assertEqual(st["io_psi_some10"], 4.57)
            self.assertIs(st["frame_guard_active"], True)
            self.assertIs(st["focus_boost_active"], True)
            self.assertIs(st["io_delegated"], True)
            self.assertIs(st["btrfs_root"], True)

            # Hostile values are sanitized safely.
            disk.clear()
            disk.update({
                "level": "calm",
                "io_qos_count": True,
                "io_psi_some10": float("nan"),
                "frame_guard_active": "yes",
                "focus_boost_active": 1,
                "io_delegated": "true",
                "btrfs_root": 1,
            })
            st = tm.governor_status()
            self.assertEqual(st["io_qos_count"], 0)
            self.assertEqual(st["io_psi_some10"], 0.0)
            self.assertIs(st["frame_guard_active"], False)
            self.assertIs(st["focus_boost_active"], False)
            self.assertIs(st["io_delegated"], False)
            self.assertIs(st["btrfs_root"], False)

    # ---------- v0.7 Performance Lab ----------

    @staticmethod
    def _fake_sysfs(files, dirs):
        """In-memory sysfs: no real paths, no symlinks, nothing to clean up."""
        return (lambda path: files.get(path)), (lambda path: dirs.get(path)), files

    def test_v07_block_scheduler_and_root_mount_parsing(self):
        self.assertEqual(tm.parse_block_scheduler("none mq-deadline [kyber] bfq"), "kyber")
        self.assertEqual(tm.parse_block_scheduler("[none] mq-deadline kyber bfq"), "none")
        self.assertEqual(tm.parse_block_scheduler("none [mq-deadline]"), "mq-deadline")
        self.assertEqual(tm.parse_block_scheduler("mq-deadline kyber [bfq]\n"), "bfq")
        self.assertEqual(tm.parse_block_scheduler("none"), "")   # dm / bio-based: nothing selectable
        self.assertEqual(tm.parse_block_scheduler(""), "")
        self.assertEqual(tm.parse_block_scheduler(None), "")
        self.assertEqual(tm.parse_block_scheduler("[] [bad;name]"), "")

        mi = ("22 1 0:21 / /proc rw - proc proc rw\n"
              "29 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n")
        self.assertEqual(tm.parse_root_mount(mi), ("259:2", "ext4", "/dev/nvme0n1p2"))
        mi_btrfs = "29 1 0:30 /@ / rw,relatime shared:1 - btrfs /dev/mapper/root rw,subvol=/@\n"
        self.assertEqual(tm.parse_root_mount(mi_btrfs), ("0:30", "btrfs", "/dev/mapper/root"))
        self.assertIsNone(tm.parse_root_mount("22 1 0:21 / /proc rw - proc proc rw\n"))
        self.assertIsNone(tm.parse_root_mount(""))

        self.assertTrue(tm._valid_devnum("259:0"))
        for bad in ("259", "a:b", "259:0:1", "", None, 259, "1:" + "9" * 8):
            self.assertFalse(tm._valid_devnum(bad), bad)

    def test_v07_resolve_root_block_io_partitions_dm_crypt_lvm(self):
        B = "/sys/dev/block/"
        C = "/sys/class/block/"
        # 1. Apple Silicon ANS NVMe: ext4 on a partition -> whole disk, `none`.
        read, listdir, _ = self._fake_sysfs({
            B + "259:2/partition": "2", B + "259:2/../dev": "259:0",
            B + "259:0/queue/scheduler": "[none] mq-deadline kyber bfq",
        }, {})
        mi = "29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), ("259:0", "none"))

        # 2. Btrfs (anonymous 0:N) on dm-crypt on an NVMe partition (Omarchy default).
        read, listdir, _ = self._fake_sysfs({
            B + "253:0/queue/scheduler": "none",
            C + "nvme0n1p2/dev": "259:2",
            B + "259:2/partition": "2", B + "259:2/../dev": "259:0",
            B + "259:0/queue/scheduler": "[none] mq-deadline kyber bfq",
        }, {B + "253:0/slaves": ["nvme0n1p2"]})
        stats = []
        mi = "29 1 0:30 /@ / rw - btrfs /dev/mapper/root rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: stats.append(p) or "253:0"),
                         ("259:0", "none"))
        self.assertEqual(stats, ["/dev/mapper/root"])

        # 3. LVM on dm-crypt on a SATA SSD: dm-1 -> dm-0 -> sda2 -> sda (`bfq`).
        read, listdir, _ = self._fake_sysfs({
            C + "dm-0/dev": "253:0", C + "sda2/dev": "8:2",
            B + "8:2/partition": "2", B + "8:2/../dev": "8:0",
            B + "8:0/queue/scheduler": "mq-deadline kyber [bfq] none",
        }, {B + "253:1/slaves": ["dm-0"], B + "253:0/slaves": ["sda2"]})
        mi = "29 1 253:1 / / rw - xfs /dev/mapper/vg-root rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), ("8:0", "bfq"))

        # 4. Container overlay / tmpfs root: nothing to resolve.
        mi = "500 400 0:39 / / rw - overlay overlay rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), (None, ""))
        self.assertEqual(tm.resolve_root_block_io("", read, listdir, lambda p: None), (None, ""))

        # 5. Slave cycle / depth > 4 never loops; hostile slave names are refused.
        read, listdir, _ = self._fake_sysfs({C + "dm-0/dev": "253:0"}, {B + "253:0/slaves": ["dm-0"]})
        mi = "29 1 253:0 / / rw - ext4 /dev/dm-0 rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), (None, ""))
        read, listdir, _ = self._fake_sysfs({}, {B + "253:0/slaves": ["../../etc"]})
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), (None, ""))
        # A partition whose parent `dev` is unreadable resolves to nothing.
        read, listdir, _ = self._fake_sysfs({B + "259:2/partition": "2"}, {})
        mi = "29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n"
        self.assertEqual(tm.resolve_root_block_io(mi, read, listdir, lambda p: None), (None, ""))

        # 6. The real host read (read-only) always returns the contract's types.
        dev, sched = tm.read_root_block_io()
        self.assertTrue(dev is None or tm._valid_devnum(dev))
        self.assertIsInstance(sched, str)

    def test_v07_io_max_policy_and_parsers(self):
        want = tm.io_max_want
        # Only a sustained writer is ever capped.
        self.assertFalse(want("none", 50.0, "critical", False))
        # `none`, `kyber`, and `mq-deadline` do not isolate buffered idle
        # writeback: cap once contended.
        self.assertTrue(want("none", 5.0, "calm", True))
        self.assertFalse(want("none", 4.9, "calm", True))
        self.assertTrue(want("kyber", 5.0, "calm", True))
        self.assertFalse(want("kyber", 4.9, "calm", True))
        self.assertTrue(want("mq-deadline", 5.0, "calm", True))
        self.assertFalse(want("mq-deadline", 4.9, "calm", True))
        # ...and memory pressure with io psi >= 2.
        self.assertTrue(want("none", 2.0, "elevated", True))
        self.assertTrue(want("kyber", 2.0, "elevated", True))
        self.assertTrue(want("mq-deadline", 2.0, "elevated", True))
        self.assertTrue(want("none", 3.0, "critical", True))
        self.assertFalse(want("none", 1.9, "critical", True))
        # Only bfq enforces idle writeback throttling until severe (>= 15).
        self.assertFalse(want("bfq", 14.9, "critical", True))
        self.assertTrue(want("bfq", 15.0, "calm", True))
        self.assertTrue(want("", 17.0, "calm", True))
        self.assertEqual(tm.io_max_reason("none", 17.2), "none io psi 17%")
        self.assertEqual(tm.io_max_reason("mq-deadline", 9.0), "mq-deadline io psi 9%")
        self.assertEqual(tm.io_max_reason("", 15.0), "io psi 15%")

        cap = tm.io_max_should_cap
        self.assertEqual(cap("batch", "calm", False, False, 6.2, True, "none"), "none io psi 6%")
        self.assertEqual(cap("batch", "calm", False, False, 9.0, True, "kyber"), "kyber io psi 9%")
        self.assertEqual(cap("batch", "calm", False, False, 9.0, True, "mq-deadline"), "mq-deadline io psi 9%")
        self.assertEqual(cap("helper", "elevated", False, False, 2.5, True, "none"), "none io psi 2%")
        self.assertEqual(cap("interactive", "calm", False, False, 17.0, True, "bfq"), "bfq io psi 17%")
        self.assertIsNone(cap("batch", "calm", False, False, 6.2, False, "none"))
        self.assertIsNone(cap("batch", "calm", False, False, 9.0, True, "bfq"))
        # Never the focused app, the compositor / shell, or protected / foreground leaves.
        self.assertIsNone(cap("batch", "critical", True, False, 50.0, True, "none"))
        self.assertIsNone(cap("batch", "critical", False, True, 50.0, True, "none"))
        self.assertIsNone(cap("protected", "critical", False, False, 50.0, True, "none"))
        self.assertIsNone(cap("foreground", "critical", False, False, 50.0, True, "none"))

        line = "259:0 rbps=max wbps=33554432 riops=max wiops=max\n8:0 rbps=max wbps=1000 riops=max wiops=max"
        self.assertEqual(tm.parse_io_max_wbps(line, "259:0"), tm.IO_MAX_WBPS)
        self.assertEqual(tm.parse_io_max_wbps(line, "8:0"), 1000)
        self.assertIsNone(tm.parse_io_max_wbps(line, "8:16"))
        self.assertIsNone(tm.parse_io_max_wbps("259:0 rbps=max wbps=max riops=max wiops=max", "259:0"))
        self.assertIsNone(tm.parse_io_max_wbps("", "259:0"))
        self.assertIsNone(tm.parse_io_max_wbps(None, "259:0"))
        self.assertEqual(tm.IO_MAX_WBPS, 33554432)
        self.assertEqual(tm.IO_MAX_WBPS_MB, 32)

        stat = "259:0 rbytes=100 wbytes=2048 rios=1 wios=2\n8:0 rbytes=5 wbytes=1000 rios=0 wios=0"
        self.assertEqual(tm.parse_io_stat_wbytes(stat), 3048)
        self.assertEqual(tm.parse_io_stat(stat), 3153)
        self.assertIsNone(tm.parse_io_stat_wbytes(""))
        self.assertEqual(tm.parse_proc_io_wbytes("read_bytes: 10\nwrite_bytes: 4096\n"), 4096)
        self.assertIsNone(tm.parse_proc_io_wbytes("rchar: 1\n"))

        root = tm.user_root()
        good = root + "/app.slice/app-x.scope"
        loaded = tm._load_saved_io_max({"saved_io_max": {
            good: "259:0", root + "/../evil": "259:0", "/etc": "8:0", good + "2": "nope", good + "3": 7}})
        self.assertEqual(loaded, {good: "259:0"})
        self.assertEqual(tm._load_saved_io_max({"saved_io_max": ["x"]}), {})

    def _v07_gov_stack(self, stack, disk, rel, live_io_max, writes, extra_read=None, fail=()):
        root = tm.user_root()
        io_prio = {rel: "no-change"}

        def fake_read_trim(path, *a):
            if path == tm.CGROOT + rel + "/io.max":
                return live_io_max.get(rel)
            if path == tm.CGROOT + rel + "/io.prio.class":
                return io_prio.get(rel)
            if path == tm.CGROOT + root + "/cgroup.controllers":
                return "cpu io memory pids"
            if extra_read is not None:
                return extra_read(path)
            return None

        def fake_cg_write(r, name, val):
            writes.append((r, name, val))
            if name in fail:
                return False            # kernel said EINVAL
            if name == "io.max" and r in live_io_max:
                dev, _, lim = val.partition(" ")
                live_io_max[r] = "" if lim == "wbps=max" else "%s rbps=max %s riops=max wiops=max" % (dev, lim)
                return True
            if name == "io.prio.class" and r in io_prio:
                io_prio[r] = val
                return True
            return False

        stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
        stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
        stack.enter_context(patch.object(tm, "read_trim", side_effect=fake_read_trim))
        stack.enter_context(patch.object(tm, "cg_write", side_effect=fake_cg_write))
        stack.enter_context(patch.object(tm, "owned_by_us", return_value=False))
        stack.enter_context(patch.object(tm, "proc_cgroup", return_value=(rel, "app-rsync.scope")))
        stack.enter_context(patch.object(tm, "unit_procs", return_value=[4242]))
        stack.enter_context(patch.object(tm, "comm", return_value="rsync"))
        stack.enter_context(patch.object(tm, "read_scope_stat", return_value={"active_anon": 0}))
        stack.enter_context(patch.object(tm, "cg_int", return_value=None))
        stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
        stack.enter_context(patch.object(tm, "read_root_block_io", return_value=("259:0", "none")))
        stack.enter_context(patch.object(tm, "read_sched_ext_ops", return_value=None))
        stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))

    def _io_ctrl_stack(self, stack, disk, writes, pre_on=(), errnos=None):
        """`user@UID.service` -> `app.slice` -> `app-graphical.slice` -> leaf,
        `Delegate=io`: io only in the root's `cgroup.controllers` (plus
        `pre_on`, cgroups that list io in `cgroup.subtree_control` already)."""
        root = tm.user_root()
        app = root + "/app.slice"
        gfx = app + "/app-graphical.slice"
        rel = gfx + "/app-rsync.scope"
        live_io_max = {}
        subtree = {root: {"cpu", "memory", "pids"}, app: {"cpu", "memory", "pids"}, gfx: {"memory", "pids"}}
        ctrls = {root: {"cpu", "io", "memory", "pids"}, app: {"cpu", "memory", "pids"}, gfx: {"cpu", "memory", "pids"}}
        order = [root, app, gfx]
        for c in pre_on:
            subtree[c].add("io")
            nxt = order.index(c) + 1
            if nxt < len(order):
                ctrls[order[nxt]].add("io")
        if gfx in pre_on:
            live_io_max[rel] = ""
        errnos = errnos if errnos is not None else {}

        def extra_read(path):
            for c in order:
                if path == tm.CGROOT + c + "/cgroup.subtree_control":
                    return " ".join(sorted(subtree[c]))
                if path == tm.CGROOT + c + "/cgroup.controllers":
                    return " ".join(sorted(ctrls[c]))
            return None

        def fake_subtree_write(r, val):
            if val == "+io":
                self.assertIn(r, disk.get("saved_io_ctrl", []), "+io written before its ownership was persisted")
            if r in errnos:
                return errnos[r]
            writes.append((r, "cgroup.subtree_control", val))
            if val == "+io":
                subtree[r].add("io")
                nxt = order.index(r) + 1
                if nxt < len(order):
                    ctrls[order[nxt]].add("io")
                else:
                    live_io_max[rel] = ""      # the leaf gets its io files
            else:
                subtree[r].discard("io")
                if r == gfx:
                    live_io_max.pop(rel, None)
            return 0

        self._v07_gov_stack(stack, disk, rel, live_io_max, writes, extra_read=extra_read)
        stack.enter_context(patch.object(tm, "io_subtree_write", side_effect=fake_subtree_write))
        return root, app, gfx, rel, live_io_max, subtree

    def test_io_ctrl_chain_and_saved_load(self):
        root = tm.user_root()
        app, gfx = root + "/app.slice", root + "/app.slice/app-graphical.slice"
        self.assertEqual(tm.io_ctrl_chain(root, gfx + "/app-x.scope"), [root, app, gfx])
        self.assertEqual(tm.io_ctrl_chain(root, app + "/app-x.scope"), [root, app])
        self.assertEqual(tm.io_ctrl_chain(root, root + "/session.slice/x.scope"), [])
        self.assertEqual(tm.io_ctrl_chain(root, app + "/../x.scope"), [])
        self.assertEqual(tm.io_ctrl_chain(root, "/system.slice/app.slice/x.scope"), [])
        # Older governor.json without the key: nothing owned.
        self.assertEqual(tm._load_saved_io_ctrl({}), set())
        self.assertEqual(tm._load_saved_io_ctrl({"saved_io_ctrl": [root, app, "/system.slice", root + "/../x", 7]}),
                         {root, app})

    def test_io_ctrl_enables_top_down_and_releases_bottom_up(self):
        disk, writes = {}, []
        with ExitStack() as stack:
            root, app, gfx, rel, live_io_max, subtree = self._io_ctrl_stack(stack, disk, writes)
            target = {rel: ("rsync", [4242], 120.0, "120.0 MB/s")}
            caps = {rel: ("rsync", "none io psi 17%")}
            gov = tm.Governor()
            gov._apply_io_qos(target, caps)
            sub = [w for w in writes if w[1] == "cgroup.subtree_control"]
            self.assertEqual(sub, [(root, "cgroup.subtree_control", "+io"), (app, "cgroup.subtree_control", "+io"),
                                   (gfx, "cgroup.subtree_control", "+io")])
            self.assertEqual(gov.saved_io_ctrl, {root, app, gfx})
            self.assertEqual(disk["saved_io_ctrl"], sorted([root, app, gfx]))
            # The leaf's io.max exists now: capped in the same tick.
            self.assertEqual(live_io_max[rel], "259:0 rbps=max wbps=33554432 riops=max wiops=max")
            gov._apply_io_qos(target, caps)
            self.assertEqual(len([w for w in writes if w[1] == "cgroup.subtree_control"]), 3)

            # govIoQos off: leaf knobs first, then -io deepest first.
            mark = len(writes)
            gov._apply_io_qos({})
            self.assertEqual(gov._release_io_controller(), 3)
            tail = writes[mark:]
            off = [(c, "cgroup.subtree_control", "-io") for c in (gfx, app, root)]
            self.assertEqual([w for w in tail if w[1] == "cgroup.subtree_control"], off)
            self.assertLess(tail.index((rel, "io.max", "259:0 wbps=max")), tail.index(off[0]))
            self.assertLess(tail.index((rel, "io.prio.class", "no-change")), tail.index(off[0]))
            self.assertEqual(gov.saved_io_ctrl, set())
            self.assertEqual(disk["saved_io_ctrl"], [])
            self.assertNotIn("io", subtree[root] | subtree[app] | subtree[gfx])

    def test_io_ctrl_preserves_preexisting_io(self):
        disk, writes = {}, []
        with ExitStack() as stack:
            pre_on = (tm.user_root(), tm.user_root() + "/app.slice")
            root, app, gfx, rel, _, subtree = self._io_ctrl_stack(stack, disk, writes, pre_on=pre_on)
            gov = tm.Governor()
            gov._apply_io_qos({rel: ("rsync", [4242], 120.0, "120.0 MB/s")})
            self.assertEqual([w for w in writes if w[1] == "cgroup.subtree_control"],
                             [(gfx, "cgroup.subtree_control", "+io")])
            self.assertEqual(gov.saved_io_ctrl, {gfx})
            # governor-release switches off only what we switched on.
            tm.governor_release()
            self.assertEqual([w for w in writes if w[1] == "cgroup.subtree_control"],
                             [(gfx, "cgroup.subtree_control", "+io"), (gfx, "cgroup.subtree_control", "-io")])
            self.assertIn("io", subtree[root])
            self.assertIn("io", subtree[app])
            self.assertEqual(disk["saved_io_ctrl"], [])

    def test_io_ctrl_refusals_and_busy_release(self):
        disk, writes = {}, []
        errnos = {}
        with ExitStack() as stack:
            root, app, gfx, rel, _, subtree = self._io_ctrl_stack(stack, disk, writes, errnos=errnos)
            target = {rel: ("rsync", [4242], 120.0, "120.0 MB/s")}
            gov = tm.Governor()
            # +io refused in app.slice: user@ stays ours, app.slice is not retried.
            errnos[app] = tm.errno.EACCES
            gov._apply_io_qos(target)
            errnos.clear()
            gov._apply_io_qos(target)
            self.assertEqual([w for w in writes if w[1] == "cgroup.subtree_control"],
                             [(root, "cgroup.subtree_control", "+io")])
            self.assertEqual(disk["saved_io_ctrl"], [root])

            # governor-release: EBUSY / ENOENT end ownership quietly, EACCES keeps it.
            gov._apply_io_qos({})              # the leaf's io.prio.class back first
            for c in (root, app, gfx):
                subtree[c].add("io")
            disk["saved_io_ctrl"] = [root, app, gfx]
            errnos.update({gfx: tm.errno.EBUSY, app: tm.errno.ENOENT, root: tm.errno.EACCES})
            self.assertEqual(tm.governor_release(), 0)
            self.assertEqual(disk["saved_io_ctrl"], [root])
            errnos.clear()
            self.assertEqual(tm.governor_release(), 1)
            self.assertEqual(disk["saved_io_ctrl"], [])
            self.assertNotIn("io", subtree[root])

    def test_v07_io_max_cap_dedupe_focus_toggle_release_and_calm(self):
        rel = tm.user_root() + "/app.slice/app-rsync.scope"
        disk, writes = {}, []
        live_io_max = {rel: ""}
        fail = set()
        target = {rel: ("rsync", [4242], 120.0, "120.0 MB/s")}
        caps = {rel: ("rsync", "none io psi 17%")}
        capped = "259:0 rbps=max wbps=33554432 riops=max wiops=max"
        with ExitStack() as stack:
            self._v07_gov_stack(stack, disk, rel, live_io_max, writes, fail=fail)
            gov = tm.Governor()
            self.assertEqual((gov.root_blk_dev, gov.root_io_sched), ("259:0", "none"))
            self.assertTrue(gov.io_delegated)

            # 1. Cap: io.prio.class idle stays intact AND wbps=32 MiB/s on the root disk.
            gov._apply_io_qos(target, caps)
            self.assertIn((rel, "io.prio.class", "idle"), writes)
            self.assertIn((rel, "io.max", "259:0 wbps=33554432"), writes)
            self.assertEqual(live_io_max[rel], capped)
            self.assertEqual(gov.saved_io_max, {rel: "259:0"})
            self.assertEqual(disk["saved_io_max"], {rel: "259:0"})   # persisted before the write
            ev = [e for e in gov.events if e["kind"] == "io_max"]
            self.assertEqual(len(ev), 1)
            self.assertEqual((ev[0]["app"], ev[0]["mb"], ev[0]["reason"]), ("rsync", 32, "none io psi 17%"))
            # Deduped while already capped: no second write, no second event.
            n_writes = len(writes)
            gov._apply_io_qos(target, caps)
            self.assertEqual(len([w for w in writes[n_writes:] if w[1] == "io.max"]), 0)
            self.assertEqual(len([e for e in gov.events if e["kind"] == "io_max"]), 1)
            gov.write_status([])
            self.assertEqual(tm.governor_status()["io_max_count"], 1)

            # 2. Focus restores immediately.
            gov.on_focus(4242)
            self.assertIn((rel, "io.max", "259:0 wbps=max"), writes)
            self.assertEqual(live_io_max[rel], "")
            self.assertEqual(gov.saved_io_max, {})
            self.assertTrue(any(e["kind"] == "unnap" for e in gov.events))

            # 3. govIoQos OFF (tick calls _apply_io_qos({})) restores immediately.
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], capped)
            gov._apply_io_qos({})
            self.assertEqual(live_io_max[rel], "")
            self.assertEqual(gov.saved_io_max, {})

            # 4. Scope leaves the I/O QoS targets: cap lifted.
            gov._apply_io_qos(target, caps)
            gov._apply_io_qos({tm.user_root() + "/app.slice/other.scope": target[rel]}, {})
            self.assertEqual(live_io_max[rel], "")

            # 5. Still a target but I/O pressure calm for 2 ticks: cap lifted, no re-cap.
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], capped)
            gov.io_calm_ticks = 1
            gov._apply_io_qos(target, {})
            self.assertEqual(live_io_max[rel], capped)          # hysteresis: 1 calm tick is not enough
            gov.io_calm_ticks = 2
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], "")
            self.assertEqual(gov.saved_io_max, {})
            gov.io_calm_ticks = 0

            # 6. A wbps limit someone else wrote is never overridden, and a cap
            #    of ours changed since is dropped without a write.
            live_io_max[rel] = "259:0 rbps=max wbps=1048576 riops=max wiops=max"
            n_writes = len(writes)
            gov._apply_io_qos(target, caps)
            self.assertEqual([w for w in writes[n_writes:] if w[1] == "io.max"], [])
            self.assertEqual(gov.saved_io_max, {})
            live_io_max[rel] = ""
            gov._apply_io_qos(target, caps)
            live_io_max[rel] = "259:0 rbps=max wbps=2097152 riops=max wiops=max"
            gov._apply_io_qos({})
            self.assertEqual(live_io_max[rel], "259:0 rbps=max wbps=2097152 riops=max wiops=max")
            self.assertEqual(gov.saved_io_max, {})
            live_io_max[rel] = ""

            # 7. Not delegated / unknown root disk: io.max is never touched.
            gov.io_delegated = False
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], "")
            gov.io_delegated = True
            gov.root_blk_dev = None
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], "")
            gov.root_blk_dev = "259:0"

            # 7b. A rejected io.max write (EINVAL) rolls back and is not retried every tick.
            fail.add("io.max")
            n_writes = len(writes)
            gov._apply_io_qos(target, caps)
            gov._apply_io_qos(target, caps)
            self.assertEqual(len([w for w in writes[n_writes:] if w[1] == "io.max"]), 1)
            self.assertEqual(gov.saved_io_max, {})
            self.assertIn((rel, "259:0"), gov.io_max_failed)
            gov._apply_io_qos(target, {})        # storm over: the failure memo is forgotten
            self.assertEqual(gov.io_max_failed, set())
            fail.clear()

            # 8. governor-release (crash recovery / CLI) restores from governor.json.
            gov._apply_io_qos(target, caps)
            self.assertEqual(live_io_max[rel], capped)
            restored = tm.governor_release()
            self.assertEqual(restored, 2)    # io.prio.class + io.max
            self.assertEqual(live_io_max[rel], "")
            self.assertEqual(disk["saved_io_max"], {})
            self.assertEqual(disk["io_max_count"], 0)
            self.assertEqual(disk["root_io_sched"], "none")
            self.assertIsNone(disk["frame_guard_reason"])

    def test_v07_full_tick_caps_only_sustained_writers(self):
        rel = tm.user_root() + "/app.slice/app-rsync.scope"
        disk, writes = {}, []
        live_io_max = {rel: ""}
        io_bytes = [0, 0]
        writing = [True]
        leaves = [[rel]]
        desk = {"blind": False, "windowed": {999}, "windowed_comms": {"foot"}, "visible": {999},
                "visible_comms": {"foot"}, "focus_rank": {}, "focus_rank_comm": {},
                "focus": 999, "fcomm": "foot", "fstate": 999}

        def fake_rw(r, pids):
            if writing[0]:
                io_bytes[0] += 50 * tm.MIB
                io_bytes[1] += 50 * tm.MIB
            return io_bytes[0], io_bytes[1]

        with ExitStack() as stack:
            self._v07_gov_stack(stack, disk, rel, live_io_max, writes)
            for name, val in (("mem_rules", {}), ("ecore_uclamp_pct", None), ("comp_stats", None),
                              ("disk_swap_used_mb", 0), ("zram_mm_bytes", 0), ("swap_free_mb", 0),
                              ("zram_stats", (0, 0)), ("cg_frozen", False), ("cg_self_psi", 0.0),
                              ("cg_exists", True), ("sched_ext_active", False), ("desktop", desk)):
                stack.enter_context(patch.object(tm, name, return_value=val))
            stack.enter_context(patch.object(tm, "gov_leaves", side_effect=lambda: list(leaves[0])))
            stack.enter_context(patch.object(tm, "scope_io_rw_bytes", side_effect=fake_rw))
            stack.enter_context(patch.object(tm, "cg_reclaim_stats", side_effect=AssertionError("no reclaim")))
            stack.enter_context(patch.object(tm, "read_scope_stat", return_value=tm.parse_memory_stat("")))
            gov = tm.Governor()
            stack.enter_context(patch.object(gov, "note_focus", return_value=(999, "foot")))
            gov.io_psi_some10 = 6.0

            def run(now):
                gov.full_tick("calm", now, None, "auto", 0, 0, reclaim_on=False, app_nap_on=False,
                              io_qos_on=True, timerslack_on=False)

            run(100.0)          # baseline reading
            run(101.0)          # 50 MB/s written: 1 hot tick
            self.assertEqual(gov.io_whot_ticks[rel], 1)
            self.assertEqual(live_io_max[rel], "")
            self.assertIn(rel, gov.io_idle_scopes)          # idle I/O priority does not wait
            run(102.0)          # 2 hot ticks on a `none` queue at io psi 6%: capped
            self.assertEqual(live_io_max[rel], "259:0 rbps=max wbps=33554432 riops=max wiops=max")
            ev = [e for e in gov.events if e["kind"] == "io_max"]
            self.assertEqual([(e["app"], e["mb"], e["reason"]) for e in ev], [("rsync", 32, "none io psi 6%")])
            self.assertEqual(disk["io_max_count"], 1)
            self.assertEqual(disk["root_io_sched"], "none")
            # Writer pauses while the disk is still contended: the cap holds (hysteresis).
            writing[0] = False
            run(103.0)
            self.assertEqual(gov.io_whot_ticks[rel], 0)
            self.assertEqual(gov.saved_io_max, {rel: "259:0"})
            # The scope goes away: cap lifted, bookkeeping dropped.
            leaves[0] = []
            run(104.0)
            self.assertEqual(live_io_max[rel], "")
            self.assertEqual(gov.saved_io_max, {})
            self.assertNotIn(rel, gov.io_whot_ticks)

    def test_v07_io_calm_ticks_and_toggle_off_through_tick(self):
        rel = tm.user_root() + "/app.slice/app-rsync.scope"
        disk, writes = {}, []
        live_io_max = {rel: ""}
        psi = [1.0]
        prefs = {"govIoQos": True, "govTimerslack": False, "govAppNap": False, "govReclaim": False}
        target = {rel: ("rsync", [4242], 0.0, "io psi")}
        with ExitStack() as stack:
            self._v07_gov_stack(stack, disk, rel, live_io_max, writes)
            stack.enter_context(patch.object(tm, "read_prefs", side_effect=lambda: dict(prefs)))
            stack.enter_context(patch.object(tm, "vm_swappiness", return_value=60))
            stack.enter_context(patch.object(tm, "zram_stats", return_value=(0, 0)))
            stack.enter_context(patch.object(tm, "swap_free_mb", return_value=0))
            stack.enter_context(patch.object(tm, "refault_file_pages", return_value=None))
            stack.enter_context(patch.object(tm, "cpu_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "io_psi_some", side_effect=lambda: psi[0]))
            stack.enter_context(patch.object(tm, "cg_io_psi", return_value=None))
            stack.enter_context(patch.object(tm, "cpu_topology", return_value=None))
            stack.enter_context(patch.object(tm, "sched_ext_active", return_value=False))
            stack.enter_context(patch.object(tm, "focused_pid", return_value=None))
            gov = tm.Governor()
            # The scope stays an I/O QoS target every tick; caps come from the storm only.
            stack.enter_context(patch.object(gov, "full_tick", side_effect=lambda *a, **k: gov._apply_io_qos(
                target, {rel: ("rsync", "io psi 20%")} if psi[0] >= 15.0 else {})))
            psi[0] = 20.0
            gov.tick(60.0, 0.0)
            self.assertEqual(gov.io_calm_ticks, 0)
            self.assertEqual(gov.saved_io_max, {rel: "259:0"})
            psi[0] = 1.0
            gov.tick(60.0, 0.0)
            self.assertEqual(gov.io_calm_ticks, 1)
            self.assertEqual(gov.saved_io_max, {rel: "259:0"})   # one calm tick: still capped
            gov.tick(60.0, 0.0)
            self.assertEqual(gov.io_calm_ticks, 2)
            self.assertEqual(gov.saved_io_max, {})               # two calm ticks: lifted
            self.assertEqual(live_io_max[rel], "")
            # Storm again, then the toggle goes OFF: tick restores before full_tick.
            psi[0] = 20.0
            gov.tick(60.0, 0.0)
            self.assertEqual(gov.saved_io_max, {rel: "259:0"})
            prefs["govIoQos"] = False
            gov.tick(60.0, 0.0)
            self.assertEqual(gov.saved_io_max, {})
            self.assertEqual(live_io_max[rel], "")

    def test_v07_sched_ext_ops_and_cooperation(self):
        files = {}
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: files.get(p)):
            self.assertIsNone(tm.read_sched_ext_ops())
            files["/sys/kernel/sched_ext/state"] = "disabled"
            files["/sys/kernel/sched_ext/root/ops"] = "rusty"
            self.assertIsNone(tm.read_sched_ext_ops())
            files["/sys/kernel/sched_ext/state"] = "enabled"
            self.assertEqual(tm.read_sched_ext_ops(), "rusty")
            files["/sys/kernel/sched_ext/root/ops"] = "lavd_1.0.13_g8b1f2c0_aarch64_unknown_linux_gnu"
            self.assertEqual(tm.read_sched_ext_ops(), "lavd_1.0.13_g8b1f2c0_aarch64_unknown_linux_gnu")
            files["/sys/kernel/sched_ext/root/ops"] = ""
            self.assertIsNone(tm.read_sched_ext_ops())
            files["/sys/kernel/sched_ext/root/ops"] = "bad name;rm"
            self.assertIsNone(tm.read_sched_ext_ops())
            files.pop("/sys/kernel/sched_ext/root/ops")
            self.assertIsNone(tm.read_sched_ext_ops())
        self.assertTrue(tm.read_sched_ext_ops() is None or isinstance(tm.read_sched_ext_ops(), str))

        disk = {}
        scx = [True]
        prefs = {"govIoQos": False, "govTimerslack": False, "govAppNap": True, "govSessionBoost": "on"}
        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "read_prefs", side_effect=lambda: dict(prefs)))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm, "vm_swappiness", return_value=60))
            stack.enter_context(patch.object(tm, "zram_stats", return_value=(0, 0)))
            stack.enter_context(patch.object(tm, "swap_free_mb", return_value=0))
            stack.enter_context(patch.object(tm, "refault_file_pages", return_value=None))
            stack.enter_context(patch.object(tm, "cpu_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "io_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "cpu_topology", return_value=None))
            stack.enter_context(patch.object(tm, "session_uclamp_target", return_value=512))
            stack.enter_context(patch.object(tm, "sched_ext_active", side_effect=lambda: scx[0]))
            stack.enter_context(patch.object(tm, "read_sched_ext_ops", side_effect=lambda: "rusty" if scx[0] else None))
            stack.enter_context(patch.object(tm, "read_root_block_io", return_value=(None, "")))
            stack.enter_context(patch.object(tm, "focused_pid", return_value=None))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))
            gov = tm.Governor()
            uclamp = stack.enter_context(patch.object(gov, "_apply_session_task_uclamp"))
            gov.tick(60.0, 0.0)
            # scx owns placement: session uclamp is released (None), never applied.
            uclamp.assert_called_with(None)
            self.assertEqual(gov.sched_ext_ops, "rusty")
            st = tm.governor_status()
            self.assertEqual(st["sched_ext_ops"], "rusty")
            self.assertIs(st["sched_ext"], True)
            # scx gone: ops cleared, session uclamp target applied again.
            scx[0] = False
            gov.tick(60.0, 0.0)
            uclamp.assert_called_with(512)
            self.assertIsNone(gov.sched_ext_ops)
            self.assertIsNone(tm.governor_status()["sched_ext_ops"])

    def test_v07_gpu_busy_sampler(self):
        D = "/sys/class/drm/"
        files = {D + "card0/device/gpu_busy_percent": "86",
                 D + "card1/device/agx_stats": "busy_ns 1\nutil1 40.0\nutil2 93.5\n"}
        listing = ["card0", "card1", "card0-DP-1", "renderD128", "version"]
        read = files.get
        self.assertEqual(tm.gov_gpu_busy_pct(D.rstrip("/"), read, lambda p: listing), 93.5)
        files[D + "card1/device/agx_stats"] = "util1 12\n"
        self.assertEqual(tm.gov_gpu_busy_pct(D.rstrip("/"), read, lambda p: listing), 86.0)
        files[D + "card0/device/gpu_busy_percent"] = "250"
        self.assertEqual(tm.gov_gpu_busy_pct(D.rstrip("/"), read, lambda p: listing), 100.0)
        self.assertIsNone(tm.gov_gpu_busy_pct(D.rstrip("/"), {}.get, lambda p: listing))
        self.assertIsNone(tm.gov_gpu_busy_pct(D.rstrip("/"), read, lambda p: None))
        v = tm.gov_gpu_busy_pct()   # real host, read-only
        self.assertTrue(v is None or 0.0 <= v <= 100.0)

    def test_v07_frame_guard_gpu_cpu_hysteresis_and_reason(self):
        trig = tm.frame_guard_trigger
        self.assertIsNone(trig("calm", 0.0, False, 0.0, 86.0, 1, 91.0, 2))
        self.assertEqual(trig("calm", 0.0, False, 0.0, 86.0, 2, None, 0), "gpu 86%")
        self.assertEqual(trig("calm", 0.0, False, 0.0, None, 0, 91.0, 3), "cpu 91%")
        self.assertEqual(trig("calm", 17.2, False, 0.0, 86.0, 2, 91.0, 3), "io psi 17%")
        self.assertEqual(trig("critical", 17.2, True, 40.0, 86.0, 2, 91.0, 3), "critical")
        self.assertEqual(trig("calm", 0.0, True, 42.4, None, 0, None, 0), "cpu pressure 42%")
        calm = tm.frame_guard_calm
        self.assertTrue(calm("calm", 1.9, False, 0, 0))
        self.assertFalse(calm("calm", 2.0, False, 0, 0))     # io psi 2..5: neither load nor calm
        self.assertFalse(calm("calm", 0.0, False, 1, 0))     # GPU over the line, streak too short
        self.assertFalse(calm("calm", 0.0, False, 0, 2))
        self.assertFalse(calm("calm", 0.0, True, 0, 0))
        self.assertFalse(calm("elevated", 0.0, False, 0, 0))

        disk = {}
        hypr_opts = {"render:direct_scanout": "0", "decoration:blur:enabled": "1",
                     "decoration:shadow:enabled": "1"}
        gpu = [86.0]
        cpu_t = [(0, 0)]
        prefs = {"govFrameGuard": True, "govIoQos": False, "govTimerslack": False, "govAppNap": False}

        def fake_kw(opt, val):
            if opt in hypr_opts:
                hypr_opts[opt] = str(val)
                return True
            return False

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "hypr_get_option_str", side_effect=hypr_opts.get))
            stack.enter_context(patch.object(tm, "hypr_keyword", side_effect=fake_kw))
            stack.enter_context(patch.object(tm, "read_prefs", side_effect=lambda: dict(prefs)))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm, "vm_swappiness", return_value=60))
            stack.enter_context(patch.object(tm, "zram_stats", return_value=(0, 0)))
            stack.enter_context(patch.object(tm, "swap_free_mb", return_value=0))
            stack.enter_context(patch.object(tm, "refault_file_pages", return_value=None))
            stack.enter_context(patch.object(tm, "cpu_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "io_psi_some", return_value=0.0))
            stack.enter_context(patch.object(tm, "cpu_topology", return_value=None))
            stack.enter_context(patch.object(tm, "sched_ext_active", return_value=False))
            stack.enter_context(patch.object(tm, "read_sched_ext_ops", return_value=None))
            stack.enter_context(patch.object(tm, "read_root_block_io", return_value=(None, "")))
            stack.enter_context(patch.object(tm, "is_ac_power", return_value=False))
            stack.enter_context(patch.object(tm, "focused_pid", return_value=None))
            stack.enter_context(patch.object(tm, "gov_gpu_busy_pct", side_effect=lambda: gpu[0]))
            stack.enter_context(patch.object(tm, "cpu_times", side_effect=lambda: (cpu_t[0][0], cpu_t[0][1], [])))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))
            gov = tm.Governor()

            def step(gpu_pct, cpu_pct):
                gpu[0] = gpu_pct
                b, t = cpu_t[0]
                cpu_t[0] = (b + int(cpu_pct), t + 100)
                gov.tick(60.0, 0.0)

            # GPU >= 80% for 1 tick: nothing; 2 ticks: blur/shadow off, reason "gpu 86%".
            step(86.0, 10.0)
            self.assertFalse(gov.frame_guard_active)
            self.assertIsNone(gov.frame_guard_reason)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "1")
            step(86.0, 10.0)
            self.assertTrue(gov.frame_guard_active)
            self.assertEqual(gov.frame_guard_reason, "gpu 86%")
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "0")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "0")
            ev = [e for e in gov.events if e["kind"] == "frame_guard"]
            self.assertEqual([e["reason"] for e in ev], ["gpu 86%"])
            self.assertEqual(tm.governor_status()["frame_guard_reason"], "gpu 86%")

            # An interrupted streak resets the counter.
            gov.gpu_hot_ticks = 0
            gov._update_frame_guard(False, False, 0.0)
            self.assertIsNone(gov.frame_guard_reason)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "1")
            step(86.0, 10.0)
            step(50.0, 10.0)
            step(86.0, 10.0)
            self.assertEqual(gov.gpu_hot_ticks, 1)

            # CPU >= 85% needs 3 consecutive ticks (the first tick after the gap
            # sets the /proc/stat baseline in this sequence already).
            gpu[0] = 10.0
            gov.cpu_hot_ticks = 0
            step(10.0, 91.0)
            step(10.0, 91.0)
            self.assertEqual(gov.cpu_hot_ticks, 2)
            self.assertFalse(gov.frame_guard_active)
            step(10.0, 91.0)
            self.assertEqual(gov.cpu_hot_ticks, 3)
            self.assertTrue(gov.frame_guard_active)
            self.assertEqual(gov.frame_guard_reason, "cpu 91%")
            gov.write_status([])
            self.assertEqual(tm.governor_status()["frame_guard_reason"], "cpu 91%")

            # The activation reason is kept while the load changes shape.
            gov._update_frame_guard(True, True, 150.0, "io psi 17%")
            self.assertEqual(gov.frame_guard_reason, "cpu 91%")
            # Exact 10 s calm restore hysteresis; a not-calm tick starts it over.
            gov._update_frame_guard(True, False, 190.0)
            gov._update_frame_guard(True, False, 195.0, None, False)
            self.assertIsNone(gov.frame_guard_calm_since)
            gov._update_frame_guard(True, False, 200.0)
            gov._update_frame_guard(True, False, 209.9)
            self.assertTrue(gov.frame_guard_active)
            self.assertEqual(gov.frame_guard_reason, "cpu 91%")
            gov._update_frame_guard(True, False, 210.0)
            self.assertFalse(gov.frame_guard_active)
            self.assertIsNone(gov.frame_guard_reason)
            self.assertEqual(hypr_opts["decoration:blur:enabled"], "1")
            self.assertEqual(hypr_opts["decoration:shadow:enabled"], "1")
            gov.write_status([])
            self.assertIsNone(tm.governor_status()["frame_guard_reason"])

            # Toggle OFF: counters reset, every Hyprland value restored exactly.
            prefs["govFrameGuard"] = False
            gov.tick(60.0, 0.0)
            self.assertEqual((gov.gpu_hot_ticks, gov.cpu_hot_ticks), (0, 0))
            self.assertEqual(hypr_opts, {"render:direct_scanout": "0", "decoration:blur:enabled": "1",
                                         "decoration:shadow:enabled": "1"})

    def test_v07_governor_status_json_contract(self):
        disk = {}
        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda v: disk.clear() or disk.update(v) or True))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm, "read_root_block_io", return_value=("259:0", "kyber")))
            stack.enter_context(patch.object(tm, "read_sched_ext_ops", return_value=None))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))
            gov = tm.Governor()
            st = tm.governor_status()   # straight after the start-up release
            self.assertEqual(st["root_io_sched"], "kyber")
            self.assertEqual(st["io_max_count"], 0)
            self.assertIsNone(st["sched_ext_ops"])
            self.assertIsNone(st["frame_guard_reason"])

            gov.saved_io_max = {tm.user_root() + "/app.slice/a.scope": "259:0"}
            gov.sched_ext_ops = "bpfland"
            gov.frame_guard_active = True
            gov.frame_guard_reason = "io psi 17%"
            gov.write_status([])
            st = tm.governor_status()
            for key, typ in (("root_io_sched", str), ("io_max_count", int)):
                self.assertIsInstance(st[key], typ)
            self.assertEqual(st["root_io_sched"], "kyber")
            self.assertEqual(st["io_max_count"], 1)
            self.assertEqual(st["sched_ext_ops"], "bpfland")
            self.assertEqual(st["frame_guard_reason"], "io psi 17%")
            # Every v0.6 field is still there.
            for key in ("io_qos_count", "io_psi_some10", "frame_guard_active", "focus_boost_active",
                        "io_delegated", "btrfs_root", "sched_ext", "timerslack_count", "cpu_idle_count"):
                self.assertIn(key, st)
            # An inactive Frame-Guard never reports a stale reason.
            gov.frame_guard_active = False
            gov.write_status([])
            self.assertIsNone(tm.governor_status()["frame_guard_reason"])

            # Hostile governor.json values are sanitized.
            disk.clear()
            disk.update({"level": "calm", "root_io_sched": "[kyber]\n; rm", "io_max_count": True,
                         "sched_ext_ops": 7, "frame_guard_reason": 3})
            st = tm.governor_status()
            self.assertEqual(st["root_io_sched"], "")
            self.assertEqual(st["io_max_count"], 0)
            self.assertIsNone(st["sched_ext_ops"])
            self.assertIsNone(st["frame_guard_reason"])
            disk.update({"root_io_sched": "mq-deadline", "io_max_count": 10 ** 9,
                         "sched_ext_ops": "x" * 200, "frame_guard_reason": "y" * 500})
            st = tm.governor_status()
            self.assertEqual(st["root_io_sched"], "mq-deadline")
            self.assertEqual(st["io_max_count"], 4096)
            self.assertIsNone(st["sched_ext_ops"])
            self.assertLessEqual(len(st["frame_guard_reason"]), 64)
            disk["io_max_count"] = -3
            self.assertEqual(tm.governor_status()["io_max_count"], 0)

    def test_v07_victim_io_psi_probe_cooldown_and_persistent_power_orig(self):
        # 1. Lone writer pushing system PSI to 25% while desktop victims are 0.0% MUST NOT cap.
        v = tm.victim_io_psi(0.0, 0.0, 25.0)
        self.assertEqual(v, 0.0)
        self.assertFalse(tm.io_max_want("kyber", v, "calm", True))
        self.assertFalse(tm.io_max_want("none", v, "critical", True))
        # Focused app stalling at 6% triggers kyber cap.
        self.assertEqual(tm.victim_io_psi(0.0, 6.0, 25.0), 6.0)
        self.assertTrue(tm.io_max_want("kyber", 6.0, "calm", True))
        # Fallback when neither cgroup io.pressure is readable.
        self.assertEqual(tm.victim_io_psi(None, None, 18.0), 18.0)

        # 2. 15-tick probe lift arms 6-tick cooldown in _apply_io_max.
        rel = tm.user_root() + "/app.slice/app-writer.scope"
        disk = {}
        live_io_max = {rel: ""}

        def fake_read(path, *a):
            if path == tm.CGROOT + rel + "/io.max":
                return live_io_max[rel]
            return None

        def fake_write(r, name, val):
            if r == rel and name == "io.max":
                if "wbps=max" in val:
                    live_io_max[rel] = ""
                else:
                    live_io_max[rel] = "259:0 rbps=max wbps=%d riops=max wiops=max" % tm.IO_MAX_WBPS
                return True
            return False

        with ExitStack() as stack:
            stack.enter_context(patch.object(tm, "gov_state", side_effect=lambda: dict(disk)))
            stack.enter_context(patch.object(tm, "gov_write_state", side_effect=lambda d: disk.clear() or disk.update(d) or True))
            stack.enter_context(patch.object(tm, "read_trim", side_effect=fake_read))
            stack.enter_context(patch.object(tm, "cg_write", side_effect=fake_write))
            stack.enter_context(patch.object(tm, "marker_units", return_value=[]))
            stack.enter_context(patch.object(tm.sys, "stderr", unittest.mock.Mock()))
            gov = tm.Governor()
            gov.io_delegated = True
            gov.root_blk_dev = "259:0"
            gov.cap_io_psi = 6.0
            gov._apply_io_max({rel}, {rel: ("writer", "kyber io psi 6%")})
            self.assertIn(rel, gov.saved_io_max)
            # Hold for 14 ticks: still capped.
            for _ in range(tm.IO_MAX_PROBE_TICKS - 1):
                gov._apply_io_max({rel}, {rel: ("writer", "kyber io psi 6%")})
            self.assertIn(rel, gov.saved_io_max)
            # 15th tick: probe lifts cap and arms cooldown.
            gov._apply_io_max({rel}, {rel: ("writer", "kyber io psi 6%")})
            self.assertNotIn(rel, gov.saved_io_max)
            self.assertEqual(gov.io_probe_cooldown, tm.IO_MAX_PROBE_COOLDOWN_TICKS)

        # 3. Persistent focus-boost-orig survives empty runtime governor.json (reboot).
        with tempfile.TemporaryDirectory() as tmp:
            old_st = tm._dirs.pop("st", None)
            try:
                with patch.dict(os.environ, {"XDG_STATE_HOME": tmp}):
                    tm._write_persistent_power_orig("balanced")
                    self.assertEqual(tm._load_saved_power_profile({}), ("balanced", "performance"))
                    tm._clear_persistent_power_orig()
                    self.assertIsNone(tm._load_saved_power_profile({}))
            finally:
                st_dir = tm._dirs.pop("st", None)
                if st_dir is not None:
                    os.close(st_dir.fd)
                if old_st is not None:
                    tm._dirs["st"] = old_st


if __name__ == "__main__":
    unittest.main()
