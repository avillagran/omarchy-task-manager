"""Light engine: RAM-adaptive profile, governor classes and policy, memory
reclaim, ANR guard and dialog cleanup, veil-sync planner. Mirrors the Rust
tests in bin/task-manager-rs/src/{governor,anr,veil,main,hypr}.rs, value for
value, so both engines stay in step.
Run: python3 -B -I -m unittest discover -s tests -p 'test_*.py'"""
import errno
import importlib.util
import os
import tempfile
import time
import unittest
from unittest.mock import patch

_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "bin", "task_manager_light.py")
_spec = importlib.util.spec_from_file_location("tm_light_rel", _path)
tm = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(tm)
M = tm.MIB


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


class Profiles(unittest.TestCase):
    def test_profiles_scale_with_ram(self):
        P = tm.MemProfile.for_total_mb
        p8 = P(7800)
        self.assertEqual((p8.default_max_ram_pct, p8.min_leaf_mb, p8.floor_mb, p8.freeze_floor_mb), (91, 96, 128, 32))
        self.assertEqual((p8.elevated_enter, p8.elevated_exit, p8.critical_enter, p8.critical_exit), (20.0, 26.0, 11.0, 15.0))
        self.assertEqual((p8.idle_elevated_s, p8.idle_critical_s, p8.budget_elevated_mb, p8.budget_critical_mb), (90, 25, 128, 256))
        self.assertEqual(p8.sweep_budget_mb, 1950)
        self.assertEqual(P(1024).sweep_budget_mb, 384)
        p = P(15800)    # 16 GB M2
        self.assertEqual((p.default_max_ram_pct, p.min_leaf_mb, p.floor_mb, p.freeze_floor_mb), (90, 128, 192, 48))
        self.assertEqual((p.elevated_enter, p.elevated_exit, p.critical_enter, p.critical_exit), (25.0, 30.0, 14.0, 18.0))
        self.assertEqual((p.idle_elevated_s, p.idle_critical_s, p.budget_elevated_mb, p.budget_critical_mb), (60, 20, 384, 768))
        self.assertEqual((p.idle_cap_pct_elevated, p.idle_cap_pct_critical, p.sweep_budget_mb), (50, 80, 3950))
        p32 = P(32 * 1024)
        self.assertEqual((p32.default_max_ram_pct, p32.min_leaf_mb, p32.freeze_floor_mb, p32.sweep_budget_mb), (92, 256, 64, 8192))
        self.assertEqual((p32.idle_cap_pct_elevated, p32.idle_cap_pct_critical, p32.critical_enter), (45, 75, 11.0))
        p64 = P(64 * 1024)
        self.assertEqual((p64.default_max_ram_pct, p64.min_leaf_mb, p64.floor_mb, p64.freeze_floor_mb), (94, 384, 256, 96))
        self.assertEqual((p64.idle_elevated_s, p64.idle_critical_s, p64.budget_critical_mb, p64.sweep_budget_mb), (120, 45, 1536, 12288))
        self.assertEqual(P(41000).sweep_budget_mb, 10250)
        for total, pct in ((8192, 91), (8193, 90), (20480, 90), (20481, 92), (40960, 92), (40961, 94)):
            self.assertEqual(P(total).default_max_ram_pct, pct, total)

    def test_macbook_neo_8gb_and_low_pcore_safety(self):
        # A18 Pro (MacBook Neo): 4 E-cores + 2 P-cores -> auto disables session P-core boost.
        neo = tm.cpu_topology_from_caps([400, 400, 400, 400, 1024, 1024])
        self.assertEqual(neo, (39, 2))
        self.assertIsNone(tm.session_uclamp_target("auto", neo))
        self.assertIsNotNone(tm.session_uclamp_target("on", neo))
        self.assertIsNone(tm.session_uclamp_target("off", neo))
        # M2 Pro (8P+4E): auto enables session P-core boost.
        m2p = tm.cpu_topology_from_caps([440, 440, 440, 440] + [1024] * 8)
        self.assertEqual(m2p, (42, 8))
        self.assertIsNotNone(tm.session_uclamp_target("auto", m2p))
        self.assertIsNone(tm.session_uclamp_target("off", m2p))
        self.assertEqual(tm.parse_cpulist_count("0-1,4-5"), 4)
        # 8 GB profile stays calm in auto (no +4% nudge) and reserves 25% of zram.
        p8 = tm.MemProfile.for_total_mb(7800)
        t8 = p8.tuned("auto", 1, 2048)
        self.assertEqual((t8.elevated_enter, t8.idle_elevated_s), (p8.elevated_enter, p8.idle_elevated_s))
        self.assertEqual(tm.gov_reclaim_chunk(2048 * M, 0.0, 512 * M, "elevated", False, p8), tm.RECLAIM_CHUNK_CALM)
        swaps = "Filename Type Size Used Priority\n/dev/zram0 partition 3891200 1024000 100\n/swap/swapfile file 16777216 0 10\n"
        zt, zf = tm.zram_stats_from(swaps)
        self.assertEqual((zt, zf), (3800, 2800))
        self.assertEqual(tm.proactive_swap_free_mb(7800, zt, zf), 1850)
        self.assertEqual(tm.proactive_swap_free_mb(7800, 3800, 900), 0)
        self.assertEqual(tm.proactive_swap_free_mb(7800, 0, 0), 0)
        self.assertEqual(tm.proactive_swap_free_mb(16384, 7688, 6400), 6400)
        # New prefs validate cleanly.
        self.assertEqual(tm.pref_value("bool", "false"), False)
        self.assertEqual(tm.pref_value("session_boost", "auto"), "auto")
        self.assertEqual(tm.pref_value("session_boost", "on"), "on")
        self.assertEqual(tm.pref_value("session_boost", "off"), "off")
        self.assertIsNone(tm.pref_value("session_boost", "bogus"))

    def test_idle_cap_is_proportional_and_clamped(self):
        p = tm.MemProfile.for_total_mb(16 * 1024)
        self.assertEqual(p.idle_cap(1000 * M, "elevated"), 500 * M)
        self.assertEqual(p.idle_cap(1000 * M, "critical"), 800 * M)
        self.assertEqual(p.idle_cap(10 * M, "critical"), p.min_leaf_bytes())
        self.assertEqual(p.idle_cap(64 * 1024 * M, "critical"), p.sweep_budget_bytes())

    def test_watchdog_threshold_follows_the_ram_profile(self):
        F = tm.crit_avail_from
        self.assertEqual(F(7.0, 80.0, 90), 7.0)
        self.assertEqual(F(None, 80.0, 90), 20.0)
        self.assertEqual(F(None, None, 90), 10.0)
        self.assertEqual(F(None, None, 94), 6.0)
        self.assertEqual(F(None, 100.0, 90), 1.0)
        # Unset pref: the adaptive default; saved pref wins; env wins over
        # both. read_prefs is mocked for the WHOLE test (the user's real
        # preferences never leak in), and the env var is checked first.
        prefs = {}
        with patch.object(tm, "read_prefs", side_effect=lambda: dict(prefs)) as rp, \
                patch.object(tm.MemProfile, "current", return_value=tm.MemProfile.for_total_mb(15800)):
            with patch.dict(os.environ, {}, clear=True):
                self.assertEqual(tm.crit_avail_pct(), 10.0)
            prefs["watchMaxRam"] = 80
            with patch.dict(os.environ, {}, clear=True):
                self.assertEqual(tm.crit_avail_pct(), 20.0)
            rp.reset_mock()
            with patch.dict(os.environ, {"TM_CRIT_AVAIL_PCT": "3"}):
                self.assertEqual(tm.crit_avail_pct(), 3.0)
            rp.assert_not_called()


class Classification(unittest.TestCase):
    def test_classes(self):
        C = tm.gov_classify
        ses = "/user.slice/user-1001.slice/user@1001.service/session.slice/wayland-wm@hyprland.desktop.service"
        self.assertEqual(C(ses, [], True, True, True), "protected")
        self.assertEqual(C("/u/app.slice/hermes-gateway.service", ["hermes"], False, False, False), "service")
        self.assertEqual(C("/u/app.slice/app-hyprland-dialog-1.scope", ["hyprland-dialog"], False, True, False),
                         "protected")
        chrome = "/u/app.slice/app-com.google.Chrome-1.scope"
        self.assertEqual(C(chrome, [], True, True, True), "foreground")
        self.assertEqual(C(chrome, [], False, True, True), "interactive")
        # Sharing the focused app's comm in another scope is NOT foreground.
        self.assertEqual(C("/u/app.slice/app-Hyprland-gtk-launch-4242.scope", ["chrome"], False, False, True), "helper")
        agent = "/u/app.slice/app-t3code.slice/app-t3code-agents.slice/t3code-claude-1.scope"
        self.assertEqual(C(agent, [], False, False, False), "batch")
        self.assertEqual(C("/u/app.slice/t3code-acp-17.scope", ["t3code"], False, False, True), "batch")
        self.assertEqual(C("/u/app.slice/app-x-1.scope", ["code", "rustc"], False, False, True), "batch")
        self.assertEqual(C("/u/app.slice/app-x-1.scope", ["code", "cc1plus"], False, False, True), "batch")
        self.assertEqual(C("/u/app.slice/t3code.service", [], False, False, False), "service")
        self.assertEqual(C("/u/app.slice/t3code.service", ["t3code"], False, False, True), "service")
        self.assertEqual(C("/u/app.slice/omarchy-task-manager.service", [], False, False, False), "protected")

    def test_policies(self):
        p = tm.MemProfile.for_total_mb(16 * 1024)
        P = lambda cls, lvl, focused=False: tm.gov_policy(cls, lvl, focused, p)
        swp = lambda r: (r["swappiness"], r["min_idle_s"]) if r else None
        self.assertEqual(P("batch", "calm"), (False, None))
        sq, r = P("batch", "elevated")
        self.assertTrue(sq)
        # Proactive reclaim is anonymous-only (see SWAPPINESS_ANON_ONLY).
        self.assertEqual(tm.SWAPPINESS_ELEVATED, tm.SWAPPINESS_ANON_ONLY)
        self.assertEqual(swp(r), (tm.SWAPPINESS_ANON_ONLY, 0))
        self.assertEqual(swp(P("batch", "critical")[1]), (tm.SWAPPINESS_ANON_ONLY, 0))
        self.assertFalse(P("service", "elevated")[0])
        self.assertTrue(P("service", "critical")[0])
        self.assertIsNotNone(P("service", "elevated")[1])
        sq, r = P("helper", "elevated")
        self.assertFalse(sq)
        self.assertEqual(swp(r), (tm.SWAPPINESS_ANON_ONLY, 30))
        self.assertEqual(swp(P("helper", "critical")[1]), (200, 0))
        self.assertEqual(P("helper", "elevated", True), (False, None))
        sq, r = P("helper", "critical", True)
        self.assertTrue(not sq and r["gentle"] and r["min_idle_s"] == 0)
        self.assertEqual(swp(P("interactive", "elevated")[1]), (tm.SWAPPINESS_ANON_ONLY, 60))
        self.assertEqual(swp(P("interactive", "critical")[1]), (200, 20))
        self.assertFalse(P("interactive", "critical")[0])
        for cls in ("foreground", "protected"):
            self.assertEqual(P(cls, "critical"), (False, None))

    def test_sweep_eligibility(self):
        E = tm.sweep_eligible
        self.assertFalse(E("protected", True))
        self.assertFalse(E("foreground", True))
        self.assertTrue(E("batch", False))
        self.assertTrue(E("interactive", False))
        self.assertFalse(E("helper", False))
        self.assertTrue(E("helper", True))


class Reclaim(unittest.TestCase):
    def test_swappiness_formatting_and_fallback(self):
        anon, skip, plain, mx = tm.SWAPPINESS_ANON_ONLY, tm.RECLAIM_SKIP, tm.RECLAIM_PLAIN, tm.RECLAIM_MAX
        # A number: only with free swap, a request, and kernel support;
        # capped at 200, plain otherwise.
        self.assertEqual(tm.reclaim_arg(200, 4096, True, True), 200)
        self.assertEqual(tm.reclaim_arg(180, 4096, True, True), 180)
        self.assertEqual(tm.reclaim_arg(200, 64, True, True), plain)
        self.assertEqual(tm.reclaim_arg(0, 4096, True, True), plain)
        self.assertEqual(tm.reclaim_arg(200, 4096, False, True), plain)
        # Anonymous only: `max`, 200 on a kernel without it, and skipped
        # (never plain) without swap room or any swappiness support.
        self.assertEqual(tm.reclaim_arg(anon, 4096, True, True), mx)
        self.assertEqual(tm.reclaim_arg(anon + 50, 4096, True, True), mx)
        self.assertEqual(tm.reclaim_arg(anon, 4096, True, False), 200)
        self.assertEqual(tm.reclaim_arg(anon, 4096, False, False), skip)
        self.assertEqual(tm.reclaim_arg(anon, 64, True, True), skip)
        self.assertEqual(tm.reclaim_payload(268435456, 200), "268435456 swappiness=200")
        self.assertEqual(tm.reclaim_payload(4096, mx), "4096 swappiness=max")
        self.assertEqual(tm.reclaim_payload(1024, plain), "1024")

        def writer(seen, reject):
            def write(v):
                seen.append(v)
                if reject(v):
                    raise OSError(errno.EINVAL, "bad")
            return write
        # A number rejected with EINVAL: marked unsupported, retried plain.
        seen, num, mxok = [], [True], [True]
        self.assertTrue(tm.reclaim_with(writer(seen, lambda v: "swappiness" in v), 4096, 180, num, mxok))
        self.assertEqual(seen, ["4096 swappiness=180", "4096"])
        self.assertEqual((num, mxok), ([False], [True]))
        # `max` rejected (Linux 6.8-6.15): retried as 200, numbers still fine.
        seen, num, mxok = [], [True], [True]
        self.assertTrue(tm.reclaim_with(writer(seen, lambda v: "=max" in v), 4096, mx, num, mxok))
        self.assertEqual(seen, ["4096 swappiness=max", "4096 swappiness=200"])
        self.assertEqual((num, mxok), ([True], [False]))
        # No swappiness at all (before 6.8): an anonymous-only request gives
        # up instead of evicting file cache with a plain reclaim.
        seen, num, mxok = [], [True], [True]
        self.assertFalse(tm.reclaim_with(writer(seen, lambda v: "swappiness" in v), 4096, mx, num, mxok))
        self.assertEqual(seen, ["4096 swappiness=max", "4096 swappiness=200"])
        self.assertEqual((num, mxok), ([False], [False]))
        # EAGAIN (partial reclaim) is normal: no retry, still supported.
        calls, num, mxok = [], [True], [True]

        def eagain(v):
            calls.append(v)
            raise OSError(errno.EAGAIN, "partial")
        self.assertFalse(tm.reclaim_with(eagain, 4096, 200, num, mxok))
        self.assertFalse(tm.reclaim_with(eagain, 4096, mx, num, mxok))
        self.assertEqual(len(calls), 2)
        self.assertEqual((num, mxok), ([True], [True]))
        # Skip writes nothing at all.
        seen = []
        self.assertFalse(tm.reclaim_with(writer(seen, lambda v: False), 4096, skip, num, mxok))
        self.assertEqual(seen, [])
        # Swap growth credited to a reclaim: never negative, never above what the cgroup held.
        self.assertEqual(tm.swapped_growth(100, 164, 1000), 64)
        self.assertEqual(tm.swapped_growth(164, 100, 1000), 0)
        self.assertEqual(tm.swapped_growth(0, 5000, 1000), 1000)

    def test_cg_reclaim_counts_freed_bytes_and_stays_in_our_tree(self):
        root = tm.user_root()
        cg = root + "/app.slice/app-x.scope"
        cur = iter([900 * M, 600 * M])
        swp = iter([100 * M, 380 * M])
        writes = []
        with patch.object(tm, "mem_current", side_effect=lambda cg: next(cur)), \
                patch.object(tm, "swap_current", side_effect=lambda cg: next(swp)), \
                patch.object(tm, "swap_free_mb", return_value=4096), \
                patch.object(tm, "write_kernel_io", side_effect=lambda p, v: writes.append((p, v))), \
                patch.object(tm, "_SWAPPINESS", [True]), patch.object(tm, "_SWAPPINESS_MAX", [True]):
            # 300 MiB dropped for a 256 MiB request: credited at most the
            # request; 280 MiB of it went to swap.
            self.assertEqual(tm.cg_reclaim_stats(cg, 256 * M, 200), (256 * M, 280 * M))
        self.assertEqual(writes, [(tm.CGROOT + cg + "/memory.reclaim", "%d swappiness=200" % (256 * M))])
        # An anonymous-only request is sent as `swappiness=max`...
        writes = []
        with patch.object(tm, "mem_current", return_value=900 * M), \
                patch.object(tm, "swap_current", return_value=0), \
                patch.object(tm, "swap_free_mb", return_value=4096), \
                patch.object(tm, "write_kernel_io", side_effect=lambda p, v: writes.append(v)), \
                patch.object(tm, "_SWAPPINESS", [True]), patch.object(tm, "_SWAPPINESS_MAX", [True]):
            self.assertEqual(tm.cg_reclaim(cg, 64 * M, tm.SWAPPINESS_ANON_ONLY), 0)
            self.assertTrue(tm.reclaim_possible(tm.SWAPPINESS_ANON_ONLY, 4096))
        self.assertEqual(writes, ["%d swappiness=max" % (64 * M)])
        # ...and not sent at all when zram/swap has no room left.
        with patch.object(tm, "swap_free_mb", return_value=32), patch.object(tm, "write_kernel_io") as w, \
                patch.object(tm, "_SWAPPINESS", [True]), patch.object(tm, "_SWAPPINESS_MAX", [True]):
            self.assertEqual(tm.cg_reclaim_stats(cg, 64 * M, tm.SWAPPINESS_ANON_ONLY), (0, 0))
            self.assertFalse(tm.reclaim_possible(tm.SWAPPINESS_ANON_ONLY, 32))
            w.assert_not_called()
        with patch.object(tm, "write_kernel_io") as w:
            self.assertEqual(tm.cg_reclaim("/system.slice/x.service", 256 * M, 200), 0)
            w.assert_not_called()

    def test_freeze_drain_is_bounded(self):
        cur = [4096 * M]

        def reclaim(cg, n, swp):
            self.assertEqual(swp, tm.SWAPPINESS_ANON_ONLY)
            self.assertLessEqual(n, tm.FREEZE_DRAIN_CHUNK)
            cur[0] -= n
            return n
        with patch.object(tm, "scope_frozen", return_value=True), \
                patch.object(tm, "mem_current", side_effect=lambda cg: cur[0]), \
                patch.object(tm, "cg_reclaim", side_effect=reclaim):
            freed = tm.drain_frozen("/x", 48 * M, tm.time.monotonic() + 10)
        self.assertEqual(freed, tm.FREEZE_DRAIN_CHUNKS * tm.FREEZE_DRAIN_CHUNK)
        with patch.object(tm, "scope_frozen", return_value=False), \
                patch.object(tm, "mem_current", return_value=4096 * M), \
                patch.object(tm, "cg_reclaim") as r:
            self.assertEqual(tm.drain_frozen("/x", 48 * M, tm.time.monotonic() + 10), 0)
            r.assert_not_called()
        with patch.object(tm, "scope_frozen", return_value=True), \
                patch.object(tm, "mem_current", return_value=40 * M), patch.object(tm, "cg_reclaim") as r:
            self.assertEqual(tm.drain_frozen("/x", 48 * M, tm.time.monotonic() + 10), 0)
            r.assert_not_called()

    def test_freezable_scopes(self):
        root = tm.user_root()
        S = tm.scope_safe_pure
        self.assertTrue(S(root + "/app.slice/app-com.google.Chrome-1.scope", "app-com.google.Chrome-1.scope", ["chrome"]))
        self.assertTrue(S(root + "/app.slice/t3code-acp-17.scope", "t3code-acp-17.scope", ["claude", "node"]))
        self.assertTrue(S(root + "/app.slice/app-firefox@autostart.service", "app-firefox@autostart.service", ["firefox"]))
        self.assertFalse(S(root + "/app.slice/app-xdg-terminal-exec-9.scope", "app-xdg-terminal-exec-9.scope",
                           ["ghostty", "nvim"]))
        self.assertFalse(S(root + "/app.slice/app-hyprland-dialog-1.scope", "app-hyprland-dialog-1.scope",
                           ["hyprland-dialog"]))
        self.assertFalse(S(root + "/session.slice/app-x.scope", "app-x.scope", ["x"]))
        self.assertFalse(S(root + "/init.scope", "init.scope", ["systemd"]))
        self.assertFalse(S(root + "/app.slice/omarchy-task-manager-1.scope", "omarchy-task-manager-1.scope", ["x"]))
        self.assertFalse(S(root + "/app.slice", "app.slice", ["x"]))
        self.assertFalse(S("/system.slice/x.scope", "x.scope", ["x"]))
        self.assertIn("hyprland-dialog", tm.EXCLUDE_COMMS)
        self.assertIn("hyprland-dialog", tm.PROTECT_COMMS)

    def test_new_pref_and_events(self):
        self.assertEqual(tm.PREF_KEYS["autoOpenOnPressure"], "bool")
        for e in ("workspacev2>>", "focusedmonv2>>", "fullscreen>>", "activespecial>>", "pin>>", "activewindowv2>>"):
            self.assertIn(e, tm.FOLLOW_EVENTS)


class Sweep(unittest.TestCase):
    def test_sweep_charges_requested_bytes_and_caps_credit(self):
        far = 1e18
        c = [["a", 4096 * M]]
        req, got, n = tm.sweep_passes(c, 600 * M, 128 * M, far, lambda r, k: 300 * M)
        self.assertEqual(req, 600 * M, "budget charged with what was asked")
        self.assertEqual(got, 256 * M + 256 * M + 88 * M, "credit capped at each chunk")
        self.assertEqual(n, 1)
        c = [["a", 4096 * M], ["b", 4096 * M]]
        self.assertEqual(tm.sweep_passes(c, 300 * M, 128 * M, far, lambda r, k: 0)[:2], (300 * M, 0))
        calls = []
        req = tm.sweep_passes([["a", 4096 * M]], 600 * M, 128 * M, 0.0,
                              lambda r, k: calls.append(r) or 0, clock=lambda: 1.0)[0]
        self.assertEqual((req, calls), (0, []))
        self.assertEqual(tm.credited_drop(1000, 100, 256), 256)
        self.assertEqual(tm.credited_drop(1000, 900, 256), 100)
        self.assertEqual(tm.credited_drop(100, 900, 256), 0)

    def test_sweep_focus_states(self):
        self.assertEqual(tm.sweep_focus(42), (True, 42))
        self.assertEqual(tm.sweep_focus(tm.FOCUS_EMPTY), (True, None), "empty workspace: sweep normally")
        self.assertEqual(tm.sweep_focus(tm.FOCUS_UNKNOWN), (False, None), "IPC failed: touch nothing")
        with patch.object(tm, "desktop", return_value={"fstate": tm.FOCUS_UNKNOWN}), \
                patch.object(tm, "mem_info", return_value=(16000, 900, 0, 0, 0, 0)), \
                patch.object(tm, "gov_leaves") as leaves:
            r = tm.reclaim_sweep(True)
            leaves.assert_not_called()
        self.assertEqual((r["requested_mb"], r["reclaimed_mb"], r["scopes"]), (0, 0, 0))


class _NoLock:
    def __enter__(self):
        return self

    def __exit__(self, *_):
        return False


class Hardening(unittest.TestCase):
    """H1-H8 / M9-M15 parity with the Rust tests in main.rs."""

    def test_monitors_join_by_id_and_report_special_workspaces(self):
        mons = tm.parse_monitors([
            {"id": 0, "name": "eDP-1", "activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0, "name": ""}},
            {"id": 3, "name": "HDMI-A-1", "activeWorkspace": {"id": 5},
             "specialWorkspace": {"id": -98, "name": "special:magic"}}])
        self.assertEqual([(m["id"], m["special_ws"]) for m in mons], [(0, 0), (3, -98)])
        self.assertEqual(mons[1]["special_name"], "special:magic")
        wins = tm.parse_wins([
            {"pid": 10, "address": "0xa", "at": [0, 0], "size": [1, 1], "monitor": 3, "fullscreen": 1},
            {"pid": 11, "address": "0xb", "at": [0, 0], "size": [1, 1], "monitor": 1, "fullscreen": 2},
            {"pid": 12, "address": "0xc", "at": [0, 0], "size": [1, 1], "monitor": 0}], mons)
        self.assertEqual([w["mon"] for w in wins], ["HDMI-A-1", "", "eDP-1"])
        self.assertEqual([w["_fs"] for w in wins], [False, True, False])

    def test_focus_state_tells_empty_from_unknown(self):
        self.assertEqual(tm.parse_focus({"pid": 42, "address": "0x1"}), 42)
        self.assertIs(tm.parse_focus({}), tm.FOCUS_EMPTY)
        self.assertIs(tm.parse_focus({"pid": 0}), tm.FOCUS_EMPTY)
        self.assertIs(tm.parse_focus({"address": "", "pid": 0}), tm.FOCUS_EMPTY)
        self.assertIs(tm.parse_focus([]), tm.FOCUS_UNKNOWN)
        self.assertIs(tm.parse_focus(None), tm.FOCUS_UNKNOWN)
        # A focused window (address) whose pid is missing or bad: never Empty.
        for v in ({"address": "0x5"}, {"address": "0x5", "pid": 0}, {"address": "0x5", "pid": -1},
                  {"address": "0x5", "pid": "7"}, {"pid": -3}, {"address": "0x5", "pid": True}):
            self.assertIs(tm.parse_focus(v), tm.FOCUS_UNKNOWN, v)

    def test_protected_targets_are_refused(self):
        root = tm.user_root()
        app = root + "/app.slice/app-chrome-1.scope"
        self.assertFalse(tm.protected_pure(500, True, "chrome", app))
        for c in ("hyprland-dialog", "Hyprland", "quickshell", "qs", "pipewire", "ghostty", "bash", "task-manager", "hyprlock"):
            self.assertTrue(tm.protected_pure(500, True, c, app), c)
        self.assertIn("qs", tm.EXCLUDE_COMMS)
        self.assertIn("qs", tm.PROTECT_COMMS)
        self.assertFalse(tm.scope_safe_pure(app, "app-chrome-1.scope", ["chrome", "qs"]))
        # The shell by executable (renamed comm) is protected too.
        with patch.object(tm, "owned_by_us", return_value=True), \
                patch.object(tm, "proc_cgroup", return_value=(app, "app-chrome-1.scope")), \
                patch.object(tm, "fresh_comm", return_value="renamed"), \
                patch.object(tm, "read_trim", return_value="renamed"), \
                patch.object(tm.os, "readlink", return_value="/usr/bin/qs"):
            self.assertTrue(tm.is_protected_pid(500))
        self.assertTrue(tm.protected_pure(1, True, "chrome", app))
        self.assertTrue(tm.protected_pure(500, False, "chrome", app))
        self.assertTrue(tm.protected_pure(500, True, "chrome", None))
        self.assertTrue(tm.protected_pure(500, True, "x", root + "/session.slice/x.scope"))
        self.assertTrue(tm.protected_pure(500, True, "x", root + "/init.scope"))
        self.assertTrue(tm.protected_pure(500, True, "x", root + "/app.slice/omarchy-task-manager-1.scope"))

    def test_qs_is_refused_by_freeze_and_freeze_pid(self):
        fd = unittest.mock.Mock()
        app = tm.user_root() + "/app.slice/app-qs-1.scope"
        for cmd in (tm.cmd_freeze, tm.cmd_freeze_pid):
            with patch.object(tm, "verify", return_value=(fd, 5)), \
                    patch.object(tm, "owned_by_us", return_value=True), \
                    patch.object(tm, "proc_cgroup", return_value=(app, "app-qs-1.scope")), \
                    patch.object(tm, "fresh_comm", return_value="qs"), \
                    patch.object(tm, "anr_suppress_once") as anr, \
                    patch.object(tm, "freeze_members") as fm, \
                    patch.object(tm, "warn"):
                with self.assertRaises(SystemExit) as e:
                    cmd((500, 5))
                self.assertEqual(e.exception.code, 4)
                anr.assert_not_called()
                fm.assert_not_called()
                fd.signal.assert_not_called()

    def test_cli_abort_after_anr_restores_the_dialog_when_unwatched(self):
        fd = unittest.mock.Mock()
        # freeze: the pid changed during the ANR IPC.
        with patch.object(tm, "verify", return_value=(fd, 5)), \
                patch.object(tm, "is_protected_pid", return_value=False), \
                patch.object(tm, "fresh_comm", return_value="app"), \
                patch.object(tm, "start_time", return_value=6), \
                patch.object(tm, "anr_suppress_once", return_value=True) as anr, \
                patch.object(tm, "anr_restore_if_unwatched") as restore, \
                patch.object(tm, "warn"):
            with self.assertRaises(SystemExit) as e:
                tm.cmd_freeze((500, 5))
            self.assertEqual(e.exception.code, 3)
            anr.assert_called_once_with()
            restore.assert_called_once_with()
        # freeze-pid: frozen.json cannot be written: resumed, dialog back.
        fd = unittest.mock.Mock()
        fd.signal.return_value = True
        with patch.object(tm, "verify", return_value=(fd, 5)), \
                patch.object(tm, "is_protected_pid", return_value=False), \
                patch.object(tm, "pid_stopped", return_value=False), \
                patch.object(tm, "fresh_comm", return_value="app"), \
                patch.object(tm, "start_time", return_value=5), \
                patch.object(tm, "anr_suppress_once", return_value=True), \
                patch.object(tm, "marker_add_pid", return_value=False), \
                patch.object(tm, "anr_restore_if_unwatched") as restore, \
                patch.object(tm, "warn"):
            with self.assertRaises(SystemExit) as e:
                tm.cmd_freeze_pid((500, 5))
            self.assertEqual(e.exception.code, 1)
            self.assertEqual(fd.signal.call_args_list,
                             [unittest.mock.call(tm.signal.SIGSTOP), unittest.mock.call(tm.signal.SIGCONT)])
            restore.assert_called_once_with()

    def test_freeze_commands_refuse_protected_before_touching_anr(self):
        fd = unittest.mock.Mock()
        for cmd in (tm.cmd_freeze, tm.cmd_freeze_pid):
            with patch.object(tm, "verify", return_value=(fd, 5)), \
                    patch.object(tm, "is_protected_pid", return_value=True), \
                    patch.object(tm, "anr_suppress_once") as anr, \
                    patch.object(tm, "freeze_members") as fm, \
                    patch.object(tm, "marker_add_pid") as mark, \
                    patch.object(tm, "warn"):
                with self.assertRaises(SystemExit) as e:
                    cmd((500, 5))
                self.assertEqual(e.exception.code, 4)
                anr.assert_not_called()
                fm.assert_not_called()
                mark.assert_not_called()
                fd.signal.assert_not_called()

    def test_freeze_pid_reverifies_after_the_anr_ipc(self):
        fd = unittest.mock.Mock()
        with patch.object(tm, "verify", return_value=(fd, 5)), \
                patch.object(tm, "is_protected_pid", return_value=False), \
                patch.object(tm, "pid_stopped", return_value=False), \
                patch.object(tm, "fresh_comm", return_value="app"), \
                patch.object(tm, "start_time", return_value=6), \
                patch.object(tm, "state_lock", _NoLock), \
                patch.object(tm, "anr_suppress_once", return_value=True) as anr, \
                patch.object(tm, "marker_add_pid") as mark, \
                patch.object(tm, "warn"):
            with self.assertRaises(SystemExit):
                tm.cmd_freeze_pid((500, 5))     # the pid was reused during the ANR IPC
            anr.assert_called_once_with()
        fd.signal.assert_not_called()
        mark.assert_not_called()

    def test_auto_freeze_vetoes_the_whole_affected_set(self):
        root = tm.user_root()
        svc = root + "/app.slice/app-editor@autostart.service"
        other = root + "/app.slice/app-worker-2.scope"
        names = {10: "worker", 11: "worker", 20: "editor", 30: "chrome", 40: "pipewire", 50: "notqs"}
        comm_of = lambda p: names.get(p, "?")

        def veto(aff, focus, focus_cg=None, marked=(), mscopes=(), frozen=lambda cg: False, windowed=(20, 30)):
            facts = tm.veto_facts(focus, focus_cg, None if windowed is None else set(windowed), marked, mscopes)
            return tm.candidate_veto("worker", aff, comm_of, lambda p: p == 50, facts, frozen)
        aff = tm.affected_set([10, 11], [(svc, [10, 20])])
        self.assertEqual(aff["pids"], {10, 11, 20})
        self.assertEqual(veto(aff, 30), "shares a scope with another app's window")
        self.assertEqual(veto(aff, 20), "holds the focused window")
        aff = tm.affected_set([10, 11], [(svc, None)])
        self.assertFalse(aff["complete"])
        self.assertEqual(veto(aff, tm.FOCUS_EMPTY), "scope membership unreadable")
        aff = tm.affected_set([10, 11], [(other, [10]), (svc, [11, 40])])
        self.assertEqual(veto(aff, tm.FOCUS_EMPTY), "holds a protected process")
        self.assertEqual(veto(tm.affected_set([10, 11], [(svc, [11, 50])]), tm.FOCUS_EMPTY),
                         "holds a protected process")
        aff = tm.affected_set([10, 11], [(other, [10]), (svc, [11])])
        self.assertEqual(veto(aff, 30, svc), "holds the focused scope")
        self.assertEqual(veto(aff, 30, svc + "/sub"), "holds the focused scope")
        self.assertIsNone(veto(aff, 30, svc + "x"))
        self.assertIsNone(veto(aff, 30))
        self.assertIsNone(veto(aff, tm.FOCUS_EMPTY))
        self.assertEqual(veto(aff, tm.FOCUS_UNKNOWN), "focus unknown")
        self.assertEqual(veto(aff, tm.FOCUS_EMPTY, windowed=None), "windows unknown")
        self.assertEqual(veto(aff, tm.FOCUS_EMPTY, marked=[11]), "already frozen")
        self.assertEqual(veto(aff, tm.FOCUS_EMPTY, frozen=lambda cg: cg == svc), "already frozen")
        # An unreadable scope makes the scope unsafe for a manual freeze too.
        with patch.object(tm, "unit_procs_opt", return_value=None):
            self.assertFalse(tm.scope_safe_to_freeze(svc, "app-editor@autostart.service"))

    def test_scope_membership_covers_every_sub_cgroup(self):
        app = tm.user_root() + "/app.slice/app-x-1.scope"
        sub, deep = app + "/helper", app + "/helper/deeper"
        kids = {app: ["helper"], sub: ["deeper"], deep: []}
        procs = {app: [10, 11], sub: [12], deep: [40]}
        allp = tm.tree_procs(app, kids.get, procs.get)
        self.assertEqual(allp, [10, 11, 12, 40])
        names = {10: "x", 11: "x", 12: "x", 40: "pipewire"}
        self.assertFalse(tm.scope_safe_pure(app, "app-x-1.scope", [names[p] for p in allp]))
        self.assertIsNone(tm.tree_procs(app, kids.get, lambda cg: None if cg == sub else procs[cg]))
        self.assertIsNone(tm.tree_procs(app, lambda cg: None if cg == sub else kids[cg], procs.get))
        self.assertIsNone(tm.tree_procs(app, lambda cg: ["a"], lambda cg: []))
        facts = tm.veto_facts(tm.FOCUS_EMPTY, None, set(), [], [])
        aff = tm.affected_set([10], [(app, allp)])
        self.assertEqual(tm.candidate_veto("x", aff, names.get, lambda p: False, facts, lambda cg: False),
                         "holds a protected process")
        # The live check reads the whole subtree (here: a protected child).
        with patch.object(tm, "cg_children", side_effect=kids.get), \
                patch.object(tm, "unit_procs_opt", side_effect=procs.get), \
                patch.object(tm, "comm", side_effect=names.get), \
                patch.object(tm, "is_shell_process", return_value=False):
            tm.memo_reset()
            self.assertFalse(tm.scope_safe_to_freeze(app, "app-x-1.scope"))
            procs[deep] = [13]
            names[13] = "x"
            tm.memo_reset()
            self.assertTrue(tm.scope_safe_to_freeze(app, "app-x-1.scope"))
        tm.memo_reset()

    def test_final_veto_reruns_on_fresh_facts_after_the_anr_ipc(self):
        app = tm.user_root() + "/app.slice/app-x-1.scope"
        scopes = [(app, "app-x-1.scope")]
        names = {10: "x", 11: "x", 30: "other"}

        def run(focus, safe=True, members=lambda cg: [10, 11], mscopes=()):
            facts = tm.veto_facts(focus, None, {10, 30}, [], mscopes)
            return tm.final_veto("x", [10], scopes, facts, lambda cg, u: safe, members, names.get,
                                 lambda p: False, lambda cg: False)
        self.assertIsNone(run(30))
        self.assertEqual(run(11), "holds the focused window")
        self.assertEqual(run(tm.FOCUS_UNKNOWN), "focus unknown")
        self.assertEqual(run(tm.FOCUS_EMPTY, safe=False), "scope no longer safe to freeze")
        self.assertEqual(run(tm.FOCUS_EMPTY, members=lambda cg: None), "scope membership unreadable")
        self.assertEqual(run(tm.FOCUS_EMPTY, mscopes=[app]), "already frozen")
        # freeze_biggest: the focus moves onto the candidate DURING the ANR
        # IPC; the fresh veto inside prepare() aborts before anything stops.
        fam = [10, 11]
        stopped = []
        from contextlib import ExitStack
        with ExitStack() as es:
            for p_ in [
                    patch.object(tm, "focus_state", return_value=tm.FOCUS_EMPTY),
                    patch.object(tm, "hypr_query", return_value=[]),
                    patch.object(tm, "monitors", return_value=[]),
                    patch.object(tm, "marker_pids", return_value=[]),
                    patch.object(tm, "marker_read", return_value=([], [])),
                    patch.object(tm, "collect_background", return_value=[{"name": "x", "pid": 10, "mechanism": "scope"}]),
                    patch.object(tm, "comm_family", return_value=fam),
                    patch.object(tm, "rss_kb", return_value=600 * 1024),
                    patch.object(tm, "pid_stopped", return_value=False),
                    patch.object(tm, "family_scopes", return_value=scopes),
                    patch.object(tm, "scope_all_procs", return_value=fam),
                    patch.object(tm, "comm", side_effect=names.get),
                    patch.object(tm, "fresh_comm", side_effect=names.get),
                    patch.object(tm, "is_shell_process", return_value=False),
                    patch.object(tm, "scope_frozen", return_value=False),
                    patch.object(tm, "scope_safe_fresh", return_value=True),
                    patch.object(tm, "anr_suppress_once", return_value=True),
                    patch.object(tm, "live_veto_facts", return_value=tm.veto_facts(11, None, {11}, [], [])),
                    patch.object(tm, "_freeze_write", side_effect=lambda cg, on: stopped.append(cg) or True),
                    patch.object(tm, "_stop_member", side_effect=lambda p, c: stopped.append(p)),
                    patch.object(tm.sys, "stderr", unittest.mock.Mock()),
            ]:
                es.enter_context(p_)
            restore = es.enter_context(patch.object(tm, "anr_restore_if_unwatched"))
            self.assertIsNone(tm.freeze_biggest(set()))
        self.assertEqual(stopped, [], "nothing frozen after the focus moved")
        restore.assert_called_once_with()

    def test_unknown_focus_defers_the_auto_freeze(self):
        with patch.object(tm, "focus_state", return_value=tm.FOCUS_UNKNOWN), \
                patch.object(tm, "windows_by_pid") as wins, \
                patch.object(tm, "freeze_members") as fm:
            self.assertIs(tm.freeze_biggest(set()), tm.FREEZE_DEFERRED)
            wins.assert_not_called()
            fm.assert_not_called()

    def _freeze_log(self, persist_ok=True, members=None, freeze_ok=lambda cg: True):
        log = []

        def freeze(cg, on):
            log.append(("freeze " if on else "thaw ") + cg)
            return freeze_ok(cg) if on else True

        def stop(pid, c):
            log.append("stop %d" % pid)
            return pid * 10
        patches = [patch.object(tm, "state_lock", _NoLock),
                   patch.object(tm, "_freeze_write", side_effect=freeze),
                   patch.object(tm, "_mark_scope", side_effect=lambda cg: log.append("mark " + cg) or persist_ok),
                   patch.object(tm, "_members", side_effect=lambda cg: (members or {}).get(cg, [])),
                   patch.object(tm, "_stop_member", side_effect=stop),
                   patch.object(tm, "_cont_member", side_effect=lambda p, s: log.append("cont %d:%d" % (p, s)) or True),
                   patch.object(tm, "_mark_pid", side_effect=lambda p, s: log.append("markpid %d" % p) or persist_ok),
                   patch.object(tm, "_drain_and_squeeze", side_effect=lambda cg, d: log.append("drain " + cg)),
                   patch.object(tm, "warn")]
        return log, patches

    def test_failed_freeze_neither_drains_nor_hides_members_from_sigstop(self):
        from contextlib import ExitStack
        root = tm.user_root()
        a, b = root + "/app.slice/a.scope", root + "/app.slice/b.scope"
        log, patches = self._freeze_log(members={a: [1], b: [2]}, freeze_ok=lambda cg: cg != b)
        with ExitStack() as st:
            for p_ in patches:
                st.enter_context(p_)
            pids, scopes = tm.freeze_members("app", lambda: ([1, 2, 3], [(a, "a.scope"), (b, "b.scope")]))
            self.assertEqual(scopes, [a])
            self.assertEqual(pids, [(2, 20), (3, 30)], "b's member falls back to SIGSTOP")
            self.assertEqual(log, ["freeze " + a, "mark " + a, "freeze " + b, "stop 2", "markpid 2",
                                   "stop 3", "markpid 3", "drain " + a])
            log.clear()
            self.assertEqual(tm.freeze_members("app", lambda: None), ([], []))
            self.assertEqual(log, [])

    def test_unrecorded_freezes_and_stops_are_rolled_back(self):
        from contextlib import ExitStack
        a = tm.user_root() + "/app.slice/a.scope"
        log, patches = self._freeze_log(persist_ok=False, members={a: [1]})
        with ExitStack() as st:
            for p_ in patches:
                st.enter_context(p_)
            self.assertEqual(tm.freeze_members("app", lambda: ([1, 2], [(a, "a.scope")])), ([], []))
        self.assertEqual(log, ["freeze " + a, "mark " + a, "thaw " + a, "stop 1", "markpid 1", "cont 1:10",
                               "stop 2", "markpid 2", "cont 2:20"])
        # The real marker path: a failed frozen.json write is reported.
        with patch.object(tm, "marker_store", return_value=False):
            self.assertFalse(tm.marker_add_pid(4242, 1))
            self.assertFalse(tm.marker_add_scope(a))

    def test_lock_contention_aborts_instead_of_running_unlocked(self):
        d = tm.runtime()
        held = tm.lock_wait(d, "state.lock", 1.0)
        self.assertIsNotNone(held)
        try:
            with patch.object(tm, "LOCK_WAIT", 0.1), patch.object(tm, "warn"):
                with self.assertRaises(tm.LockUnavailable):
                    with tm.state_lock():
                        self.fail("never runs unlocked")
                ran = []
                self.assertIsNone(tm.marker_update(lambda m: ran.append(1)))
                self.assertEqual(ran, [])
                self.assertFalse(tm.marker_add_pid(4242, 1))
                prepared = []
                self.assertEqual(tm.freeze_members("app", lambda: prepared.append(1) or ([1], [])), ([], []))
                self.assertEqual(prepared, [], "prepare (ANR) never runs")
                guard = tm.AnrGuard(FakeAnr())
                guard.b.lock_fail = True
                self.assertFalse(guard.suppress())
                self.assertEqual(guard.b.evals, [])
                self.assertFalse(tm.thaw_family(os.getpid()))
                self.assertFalse(tm.squeeze_high(tm.user_root() + "/app.slice/a.scope", 1 << 26))
                # Shutdown: nothing thawed unlocked, the ANR dialog stays off.
                anr = unittest.mock.Mock()
                with patch.object(tm, "release_marked") as rel, \
                        patch.object(tm, "governor_release", return_value=0), \
                        patch.object(tm, "AnrGuard", return_value=anr), \
                        patch.object(tm.sys, "stderr", unittest.mock.Mock()):
                    tm.release_everything()
                rel.assert_not_called()
                anr.restore_if.assert_not_called()
        finally:
            os.close(held)
        self.assertTrue(tm.marker_add_pid(4242, 1))
        self.assertIn((4242, 1), tm.marker_load()["pids"])
        self.assertTrue(tm.marker_remove(4242))

    def test_freeze_squeeze_keeps_and_restores_the_users_memory_high(self):
        root = tm.user_root()
        cg = root + "/app.slice/a.scope"
        floor = 48 * M
        m = {"pids": [], "scopes": [cg], "high": {}}
        self.assertEqual(tm.squeeze_record(m, cg, "1073741824", floor), floor)
        self.assertEqual(m["high"][cg], ("1073741824", floor))
        self.assertEqual(tm.squeeze_record(m, cg, str(floor), floor), floor)
        self.assertEqual(m["high"][cg][0], "1073741824")
        rec = m["high"][cg]
        self.assertEqual(tm.high_restore_value(str(floor), rec, False, floor), "1073741824")
        self.assertIsNone(tm.high_restore_value("2147483648", rec, False, floor))
        m2 = {"pids": [], "scopes": [cg], "high": {}}
        self.assertIsNone(tm.squeeze_record(m2, cg, None, floor))
        self.assertIsNone(tm.squeeze_record(m2, cg, "1048576", floor))
        self.assertIsNone(tm.squeeze_record({"pids": [], "scopes": [], "high": {}}, cg, "max", floor))
        self.assertEqual(tm.squeeze_record(m2, cg, "max", floor), floor)
        # Legacy v1 markers wrote a variable clamp(cur/4, 96M, 512M) without
        # recording the original: ambiguous limits are preserved, never guessed "max".
        self.assertIsNone(tm.high_restore_value(str(floor), None, True, floor))
        self.assertIsNone(tm.high_restore_value(str(256 * M), None, True, floor))
        self.assertIsNone(tm.high_restore_value("123456789", None, True, floor))
        self.assertIsNone(tm.high_restore_value(str(floor), None, False, floor), "v2 untouched: never max")
        self.assertEqual(tm.align_high(floor + 4096), floor)
        m["legacy"] = []
        m["gen"], m["scope_gen"], m["pid_gen"] = 0, {}, {}
        self.assertEqual(tm.marker_parse(tm.marker_json(m)), m)
        legacy = tm.marker_parse({"pids": [[5, 6]], "scopes": [cg]})
        self.assertEqual((legacy["pids"], legacy["high"], legacy["legacy"]), ([(5, 6)], {}, [cg]))
        self.assertEqual(tm.marker_parse(tm.marker_json(legacy)), legacy)
        self.assertEqual(tm.marker_parse({"pids": [], "scopes": [], "high": {cg: {"orig": "max", "wrote": 1}}})["high"], {})
        self.assertEqual(tm.marker_parse({"scopes": [cg], "high": {cg: {"orig": "1;rm", "wrote": 1}}})["high"], {})

    def test_memory_high_ownership_is_explicit(self):
        cg = tm.user_root() + "/app.slice/a.scope"
        floor = 48 * M
        fs = str(floor)
        for cur in (fs, "1048576"):
            m = {"pids": [], "scopes": [cg], "high": {}, "legacy": []}
            self.assertIsNone(tm.squeeze_record(m, cg, cur, floor), cur)
            self.assertEqual(m["high"], {})
            self.assertEqual(tm.high_plan(True, cur, None, False, floor), tm.HIGH_DONE)
        m = {"pids": [], "scopes": [cg], "high": {}, "legacy": []}
        self.assertEqual(tm.squeeze_record(m, cg, "max", floor), floor)
        rec = m["high"][cg]
        self.assertEqual(tm.high_plan(True, fs, rec, False, floor), "max")
        self.assertEqual(tm.high_plan(True, "999", rec, False, floor), tm.HIGH_DONE)
        self.assertEqual(tm.high_plan(False, None, rec, False, floor), tm.HIGH_DONE)
        self.assertEqual(tm.high_plan(None, None, rec, False, floor), tm.HIGH_FAIL)
        self.assertEqual(tm.high_plan(True, None, rec, False, floor), tm.HIGH_FAIL)
        v2 = tm.marker_parse({"pids": [], "scopes": [cg], "high": {}})
        self.assertEqual((v2["legacy"], v2["high"]), ([], {}))
        self.assertEqual(tm.high_plan(True, fs, v2["high"].get(cg), cg in v2["legacy"], floor), tm.HIGH_DONE)
        # Legacy v1 migration: the old engine wrote clamp(cur/4, 96M, 512M),
        # e.g. 256 MiB, while a user could have set 48 MiB. Both are ambiguous
        # and preserved (never replaced with "max"); "max" is already done.
        v1 = tm.marker_parse({"pids": [], "scopes": [cg]})
        self.assertEqual(tm.high_plan(True, str(256 * M), v1["high"].get(cg), cg in v1["legacy"], floor),
                         tm.HIGH_AMBIGUOUS)
        self.assertEqual(tm.high_plan(True, fs, v1["high"].get(cg), cg in v1["legacy"], floor), tm.HIGH_AMBIGUOUS)
        self.assertEqual(tm.high_plan(True, "max", v1["high"].get(cg), cg in v1["legacy"], floor), tm.HIGH_DONE)
        # restore_scope_high: neither v2 untouched nor ambiguous v1 overwrites memory.high.
        with patch.object(tm, "cg_exists", return_value=True), \
                patch.object(tm, "read_trim", return_value=str(256 * M)), \
                patch.object(tm, "cg_write", return_value=True) as w, \
                patch.object(tm, "warn") as wn:
            self.assertTrue(tm.restore_scope_high(cg, v2))
            w.assert_not_called()
            wn.assert_not_called()
            self.assertTrue(tm.restore_scope_high(cg, v1))
            w.assert_not_called()
            wn.assert_called_once()
        # squeeze_high: a scope thawed meanwhile is never limited, and the
        # record is written BEFORE memory.high (and dropped if the write fails).
        with patch.object(tm, "state_lock", _NoLock), patch.object(tm, "scope_frozen", return_value=False), \
                patch.object(tm, "cg_write") as w:
            self.assertFalse(tm.squeeze_high(cg, floor))
            w.assert_not_called()
        order = []
        store = {"m": {"pids": [], "scopes": [cg], "high": {}, "legacy": []}}
        with patch.object(tm, "state_lock", _NoLock), patch.object(tm, "scope_frozen", return_value=True), \
                patch.object(tm, "read_trim", return_value="max"), \
                patch.object(tm, "marker_load_opt", side_effect=lambda: tm.marker_parse(tm.marker_json(store["m"]))), \
                patch.object(tm, "marker_store", side_effect=lambda m: order.append(("store", dict(m["high"])))
                             or store.update(m=m) or True), \
                patch.object(tm, "cg_write", side_effect=lambda c, n, v: order.append(("write", v)) or False):
            self.assertFalse(tm.squeeze_high(cg, floor))
        self.assertEqual(order, [("store", {cg: ("max", floor)}), ("write", str(floor)), ("store", {})])

    def test_pending_sigstop_and_unreadable_pids_are_kept(self):
        def stat(st_):
            return "9 (a b) %s 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1" % st_

        def status(pnd, shd):
            return "Name:\tx\nSigPnd:\t%s\nShdPnd:\t%s\n" % (pnd, shd)
        none_ = status("0000000000000000", "0000000000000000")
        pnd = status("0000000000040000", "0000000000000000")
        shd = status("0000000000000000", "0000000000040000")
        C = tm.classify_pid
        self.assertEqual(C(stat("S"), False, none_, 777), tm.SEEN_RUNNING)
        self.assertEqual(C(stat("S"), False, pnd, 777), tm.SEEN_STOPPED)
        self.assertEqual(C(stat("R"), False, shd, 777), tm.SEEN_STOPPED)
        self.assertEqual(C(stat("T"), False, None, 777), tm.SEEN_STOPPED)
        self.assertEqual(C(stat("t"), False, None, 777), tm.SEEN_STOPPED)
        self.assertEqual(C(stat("S"), False, status("0000000000004000", "0"), 777), tm.SEEN_RUNNING)
        self.assertEqual(C(None, False, None, 777), tm.SEEN_UNKNOWN)
        self.assertEqual(C(stat("S"), False, None, 777), tm.SEEN_UNKNOWN)
        self.assertEqual(C(None, True, None, 777), tm.SEEN_GONE)
        self.assertEqual(C(stat("S"), False, none_, 778), tm.SEEN_GONE)
        self.assertEqual(C(stat("Z"), False, none_, 777), tm.SEEN_GONE)
        m = {"pids": [(9, 777)], "scopes": [], "high": {}, "legacy": []}
        nxt, _ = tm.reconcile_pure(m, lambda cg: tm.SEEN_STOPPED, lambda p, s: C(stat("S"), False, pnd, s))
        self.assertEqual(nxt["pids"], [(9, 777)])

    def test_auto_pause_prune_keeps_unknown_entries(self):
        root = tm.user_root()
        a, b, c = (root + "/app.slice/%s.scope" % n for n in "abc")
        marker = {"pids": [(1, 1), (2, 2), (3, 3)], "scopes": [a, b, c], "high": {}, "legacy": []}
        sseen = {a: tm.SEEN_STOPPED, b: tm.SEEN_UNKNOWN, c: tm.SEEN_RUNNING}
        pseen = [tm.SEEN_STOPPED, tm.SEEN_UNKNOWN, tm.SEEN_GONE]
        p = tm.AutoPause("x", 1, ([], []), (marker["pids"], marker["scopes"]))
        self.assertTrue(tm.prune_owned(p, marker, sseen.get, lambda q, s: pseen[q - 1]))
        self.assertEqual((p.scopes, p.pids), ([a, b], [(1, 1), (2, 2)]))
        q = tm.AutoPause("x", 1, ([], []), (marker["pids"], marker["scopes"]))
        self.assertTrue(tm.prune_owned(q, None, lambda cg: tm.SEEN_RUNNING, lambda x, s: tm.SEEN_GONE))
        self.assertEqual((q.scopes, q.pids), (marker["scopes"], marker["pids"]), "unreadable: nothing forgotten")
        only = tm.AutoPause("x", 1, ([], []), ([], [b]))
        self.assertTrue(tm.prune_owned(only, marker, sseen.get, lambda q_, s: pseen[q_ - 1]))
        # The watchdog keeps an Unknown-only auto-pause in its list.
        only.notification = unittest.mock.Mock()
        with patch.object(tm, "reconcile_markers"), patch.object(tm, "marker_load_opt", return_value=marker), \
                patch.object(tm, "scope_seen", side_effect=sseen.get):
            self.assertTrue(only.prune())
        only.notification.stdin.close.assert_not_called()
        gone = tm.AutoPause("x", 1, ([], []), ([], [a]))
        self.assertFalse(tm.prune_owned(gone, {"pids": [], "scopes": []}, sseen.get, lambda q_, s: pseen[q_ - 1]))

    def test_veil_targets_must_be_live_frozen(self):
        root = tm.user_root()
        a, b = root + "/app.slice/a.scope", root + "/app.slice/b.scope"
        m = {"pids": [(5, 50), (6, 60)], "scopes": [a, b], "high": {}, "legacy": []}
        wins = [(5, "0x5"), (6, "0x6"), (7, "0x7"), (8, "0x8"), (9, "0x9")]
        cg_of = {7: a, 8: b + "/sub", 9: a + "x"}.get
        self.assertEqual(tm.frozen_addrs_pure(wins, m, lambda p, s: p == 5, cg_of, lambda cg: cg == a), {"0x5", "0x7"})
        self.assertEqual(tm.frozen_addrs_pure(wins, m, lambda p, s: True, cg_of, lambda cg: True),
                         {"0x5", "0x6", "0x7", "0x8"})

    def test_thaw_keeps_entries_that_do_not_confirm(self):
        root = tm.user_root()
        ok, stuck = root + "/app.slice/ok.scope", root + "/app.slice/stuck.scope"
        self.assertTrue(tm.scope_is_thawed(root + "/app.slice/never-%s.scope" % os.urandom(4).hex()))
        m = {"pids": [(10, 1), (11, 1)], "scopes": [ok, stuck], "high": {}, "legacy": []}
        tm.marker_store(m)
        try:
            with patch.object(tm, "comm_family", return_value=[10, 11]), \
                    patch.object(tm, "fresh_comm", return_value="app"), \
                    patch.object(tm, "family_scopes", return_value=[(ok, "ok.scope"), (stuck, "stuck.scope")]), \
                    patch.object(tm, "proc_cgroup", return_value=None), \
                    patch.object(tm, "thaw_scope_confirmed", side_effect=lambda cg, mm: cg == ok), \
                    patch.object(tm, "cont_pid_confirmed", side_effect=lambda p, s: p == 10), \
                    patch.object(tm, "signal_member") as sig:
                self.assertFalse(tm.thaw_family(10))
                sig.assert_not_called()
            left = tm.marker_load()
            self.assertEqual((left["scopes"], left["pids"]), ([stuck], [(11, 1)]))
            # A confirmed scope with an unrestorable memory.high stays too.
            with patch.object(tm, "cg_exists", return_value=True), \
                    patch.object(tm, "restore_scope_high", return_value=False), \
                    patch.object(tm, "cg_write", return_value=True), \
                    patch.object(tm, "scope_is_thawed", return_value=True):
                self.assertFalse(tm.thaw_scope_confirmed(stuck, left))
            with patch.object(tm, "cg_exists", return_value=True), \
                    patch.object(tm, "read_trim", side_effect=lambda p, *a: "0" if p.endswith("freeze")
                                 else "populated 1\nfrozen 1"):
                self.assertFalse(tm.scope_is_thawed(stuck), "frozen 1 still reported")
        finally:
            tm.marker_store({"pids": [], "scopes": [], "high": {}, "legacy": []})

    def test_reconcile_prunes_vanished_and_resumed_entries(self):
        root = tm.user_root()
        gone, thawed, frozen, flaky = (root + "/app.slice/%s.scope" % n for n in ("gone", "thawed", "frozen", "flaky"))
        m = {"pids": [(1, 1), (2, 2), (3, 3), (4, 4)], "scopes": [gone, thawed, frozen, flaky],
             "high": {thawed: ("max", 1), frozen: ("max", 1)}}
        seen = {gone: tm.SEEN_GONE, thawed: tm.SEEN_RUNNING, frozen: tm.SEEN_STOPPED}
        order = [tm.SEEN_GONE, tm.SEEN_RUNNING, tm.SEEN_STOPPED, tm.SEEN_UNKNOWN]
        nxt, resumed = tm.reconcile_pure(m, lambda cg: seen.get(cg, tm.SEEN_UNKNOWN), lambda p, s: order[p - 1])
        self.assertEqual(nxt["scopes"], [frozen, flaky])
        self.assertEqual(nxt["pids"], [(3, 3), (4, 4)])
        self.assertEqual(list(nxt["high"]), [frozen])
        self.assertEqual(resumed, [thawed])
        self.assertEqual(tm.parse_state_start("9 (a b) T 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"),
                         ("T", 777))
        # nothing_frozen() reconciles first: a stale entry cannot keep the
        # ANR dialog off forever.
        with patch.object(tm, "reconcile_markers") as rec, \
                patch.object(tm, "marker_load_opt", return_value=tm.marker_parse({})):
            self.assertTrue(tm.nothing_frozen())
            rec.assert_called_once_with()
        with patch.object(tm, "reconcile_markers"), \
                patch.object(tm, "marker_load_opt", return_value=None):
            self.assertFalse(tm.nothing_frozen())

    def test_shutdown_keeps_what_did_not_thaw_and_the_anr_dialog_off(self):
        root = tm.user_root()
        ok, stuck = root + "/app.slice/ok.scope", root + "/app.slice/stuck.scope"
        scopes, pids = tm.release_marked([(10, 1), (11, 1)], [ok, stuck], lambda cg: cg == ok, lambda p, s: p == 10)
        self.assertEqual((scopes, pids), ([ok], [(10, 1)]))
        left = {"scopes": [stuck], "pids": [(11, 1)]}
        self.assertFalse(tm.anr_release_decide(left))
        self.assertTrue(tm.anr_release_decide({"scopes": [], "pids": []}))
        # release_everything: the failed entries stay recorded, ANR stays off.
        store = {"pids": [(10, 1), (11, 1)], "scopes": [ok, stuck], "high": {}}

        def update(fn):
            m = {"pids": list(store["pids"]), "scopes": list(store["scopes"]), "high": {}}
            fn(m)
            store.update(m)
            return m
        guard = unittest.mock.Mock()
        with patch.object(tm, "marker_load_opt", return_value=dict(store)), \
                patch.object(tm, "thaw_scope_confirmed", side_effect=lambda cg, rec: cg == ok), \
                patch.object(tm, "cont_pid_confirmed", side_effect=lambda p, s: p == 10), \
                patch.object(tm, "marker_update", side_effect=update), \
                patch.object(tm, "governor_release", return_value=0), \
                patch.object(tm, "AnrGuard", return_value=guard), \
                patch.object(tm.sys, "stderr", unittest.mock.Mock()):
            tm.release_everything()
        self.assertEqual((store["scopes"], store["pids"]), ([stuck], [(11, 1)]))
        guard.restore_if.assert_not_called()

    def test_state_lock_serializes_transitions_across_holders(self):
        import threading
        base = tempfile.mkdtemp(prefix="tm-lock-test-")
        d = tm._open_child(tm._open_base(base, True))
        try:
            held = tm.lock_wait(d, "state.lock", 1.0)
            self.assertIsNotNone(held)
            t0 = time.monotonic()
            self.assertIsNone(tm.lock_wait(d, "state.lock", 0.15))
            self.assertGreaterEqual(time.monotonic() - t0, 0.15)
            os.close(held)
            fd = tm.lock_wait(d, "state.lock", 0.15)
            self.assertIsNotNone(fd)
            os.close(fd)

            def worker():
                for _ in range(10):
                    fd = tm.lock_wait(d, "state.lock", 5.0)
                    try:
                        n = int(d.read_string("counter") or "0")
                        time.sleep(0.0002)
                        d.write_atomic("counter", str(n + 1).encode())
                    finally:
                        os.close(fd)
            ts = [threading.Thread(target=worker) for _ in range(8)]
            for t in ts:
                t.start()
            for t in ts:
                t.join()
            self.assertEqual(d.read_string("counter"), "80")
            # Re-entrant per thread: nested holders never deadlock, and a
            # second thread waits for the outermost release.
            with patch.object(tm, "runtime", return_value=d), patch.object(tm, "LOCK_WAIT", 0.1), \
                    patch.object(tm, "warn") as warn:
                with tm.state_lock():
                    with tm.state_lock():
                        other = []
                        t = threading.Thread(target=lambda: other.append(tm.lock_wait(d, "state.lock", 0.1)))
                        t.start()
                        t.join()
                        self.assertEqual(other, [None])
                    self.assertIsNone(tm.lock_wait(d, "state.lock", 0.05))
                fd = tm.lock_wait(d, "state.lock", 0.1)
                self.assertIsNotNone(fd)
                os.close(fd)
                warn.assert_not_called()
        finally:
            for name in ("counter", "state.lock"):
                d.remove(name)
            os.close(d.fd)
            for p in (os.path.join(base, tm.DIR_NAME), base):
                try:
                    os.rmdir(p)
                except OSError:
                    pass


class Hypr(unittest.TestCase):
    def test_options_and_batches(self):
        self.assertTrue(tm.valid_option("misc:enable_anr_dialog"))
        self.assertFalse(tm.valid_option("misc:x; dispatch exit"))
        self.assertFalse(tm.valid_option(""))
        self.assertIs(tm.parse_option_bool({"option": "misc:enable_anr_dialog", "bool": True, "set": False}), True)
        self.assertIs(tm.parse_option_bool({"option": "x", "int": 0}), False)
        self.assertIsNone(tm.parse_option_bool({"option": "x", "str": "y"}))
        self.assertEqual(tm.batch_request(["dispatch a", "dispatch b"]), "[[BATCH]]dispatch a;dispatch b")
        for bad in ("dispatch a;dispatch exit", "dispatch a\ndispatch exit", "dispatch \x07", "dispatch é", ""):
            self.assertIsNone(tm.batch_request([bad]), repr(bad))
        self.assertIsNone(tm.batch_request([]))
        self.assertIsNone(tm.batch_request(["dispatch a"] * (tm.BATCH_MAX + 1)))
        self.assertTrue(tm.batch_ok("ok\n\n\nok", 2))
        self.assertFalse(tm.batch_ok("ok\n\n\nerror", 2))
        self.assertFalse(tm.batch_ok("", 0))
        self.assertFalse(tm.batch_ok("", 3))
        # One "ok" for three commands: two were dropped.
        self.assertFalse(tm.batch_ok("ok", 3))
        self.assertFalse(tm.batch_ok("ok\n\nok\n\nok\n\nok", 3))
        self.assertTrue(tm.batch_ok("ok\n\nok\n\nok", 3))

    def test_batch_is_one_request_per_chunk(self):
        sent = []
        with patch.object(tm, "hypr_request", side_effect=lambda r, cap: sent.append(r) or "ok\n\n\nok"):
            self.assertTrue(tm.hypr_batch(["dispatch a", "dispatch b"]))
        self.assertEqual(sent, ["[[BATCH]]dispatch a;dispatch b"])
        with patch.object(tm, "hypr_request", return_value="ok"):
            self.assertFalse(tm.hypr_batch(["dispatch a", "dispatch b", "dispatch c"]))
        with patch.object(tm, "hypr_request") as r:
            self.assertFalse(tm.hypr_batch(["dispatch a;dispatch exit"]))
            r.assert_not_called()


class FakeAnr:
    def __init__(self, dialog=True, pings=3):
        self.dialog, self.pings, self.file, self.evals = dialog, pings, None, []
        self.eval_ok = self.save_ok = True
        self.eval_noop = False      # eval answers ok but does not take
        self.cur_sig = "sigA"
        self.locks = 0
        self.lock_fail = False
        self.mute_after_eval = False    # no answer after the eval

    def get_bool(self, opt):
        return None if self.mute_after_eval and self.evals else self.dialog

    def get_int(self, opt):
        return None if self.mute_after_eval and self.evals else self.pings

    def eval(self, lua):
        self.evals.append(lua)
        if self.eval_ok and not self.eval_noop:
            if "enable_anr_dialog = false" in lua:
                self.dialog = False
            elif "enable_anr_dialog = true" in lua:
                self.dialog = True
            elif "anr_missed_pings" in lua:
                self.pings = int(lua.split("=")[2].strip(" })"))
        return self.eval_ok

    def load(self):
        return dict(self.file) if self.file else None

    def save(self, s):
        if self.save_ok:
            self.file = dict(s)
        return self.save_ok

    def clear(self):
        self.file = None

    def sig(self):
        return self.cur_sig

    def lock(self):
        self.locks += 1
        return _FailLock() if self.lock_fail else None


class _FailLock:
    def __enter__(self):
        raise tm.LockUnavailable()

    def __exit__(self, *_):
        return False


def saved(sig, dialog, pings):
    return {"sig": sig, "dialog": dialog, "pings": pings}


class Anr(unittest.TestCase):
    def test_suppress_saves_originals_first_and_restores_them(self):
        f = FakeAnr()
        g = tm.AnrGuard(f)
        self.assertFalse(g.suppressed())
        self.assertTrue(g.suppress())
        self.assertTrue(g.suppressed())
        self.assertTrue(g.suppress())       # live option already off: no second eval
        self.assertTrue(g.restore())
        self.assertFalse(g.suppressed())
        self.assertEqual(f.evals, [tm.dialog_lua(False), tm.dialog_lua(True)])
        self.assertIs(f.dialog, True)
        self.assertIsNone(f.file)
        self.assertEqual(f.locks, 3, "every transition runs under the state lock")

    def test_restart_never_saves_our_own_values(self):
        f = FakeAnr()
        tm.AnrGuard(f).suppress()
        self.assertIs(f.dialog, False)
        self.assertEqual(f.file, saved("sigA", True, 3))
        g = tm.AnrGuard(f)      # the daemon restarted with anr.json present
        self.assertTrue(g.has_saved())
        g.resync()
        self.assertTrue(g.suppressed(), "verified from the live option")
        self.assertTrue(g.restore())
        self.assertIs(f.dialog, True)
        f = FakeAnr()
        f.file = saved("sigA", True, 3)
        self.assertTrue(tm.AnrGuard(f).suppress())
        self.assertEqual(f.file, saved("sigA", True, 3))
        self.assertIs(f.dialog, False)

    def test_failed_eval_after_save_is_not_suppressed_and_retries(self):
        f = FakeAnr()
        f.eval_ok = False
        g = tm.AnrGuard(f)
        self.assertFalse(g.suppress())
        self.assertFalse(g.suppressed())
        f.eval_ok = True
        self.assertTrue(g.suppress())
        self.assertTrue(g.suppressed())
        self.assertEqual(f.file, saved("sigA", True, 3))
        self.assertEqual(f.evals, [tm.dialog_lua(False), tm.dialog_lua(False)])
        f = FakeAnr()
        f.eval_noop = True
        g = tm.AnrGuard(f)
        self.assertFalse(g.suppress())
        self.assertFalse(g.suppressed())

    def test_unverified_eval_is_not_suppressed(self):
        f = FakeAnr()
        f.mute_after_eval = True
        g = tm.AnrGuard(f)
        self.assertFalse(g.suppress())
        self.assertFalse(g.suppressed())
        self.assertEqual(f.evals, [tm.dialog_lua(False)])
        f = FakeAnr(dialog=None)
        f.mute_after_eval = True
        self.assertFalse(tm.AnrGuard(f).suppress())

    def test_lock_failure_changes_nothing(self):
        f = FakeAnr()
        f.lock_fail = True
        g = tm.AnrGuard(f)
        self.assertFalse(g.suppress())
        self.assertFalse(g.restore())
        self.assertFalse(g.restore_if(lambda: self.fail("idle() must not run unlocked")))
        self.assertEqual((f.evals, f.file), ([], None))

    def test_config_reload_mid_freeze_is_resuppressed(self):
        f = FakeAnr()
        g = tm.AnrGuard(f)
        self.assertTrue(g.suppress())
        f.dialog = True         # Hyprland reloaded its config
        g.resync()
        self.assertFalse(g.suppressed(), "anr.json alone is not proof")
        self.assertTrue(g.suppress())
        self.assertTrue(g.suppressed())
        self.assertEqual(f.evals, [tm.dialog_lua(False), tm.dialog_lua(False)])
        self.assertEqual(f.file, saved("sigA", True, 3))

    def test_previous_session_state_is_discarded(self):
        f = FakeAnr()
        f.file = saved("sigOLD", False, None)
        g = tm.AnrGuard(f)
        self.assertFalse(g.has_saved())
        self.assertTrue(g.restore())
        self.assertEqual((f.evals, f.file), ([], None))
        f = FakeAnr()
        f.file = saved("sigOLD", False, None)
        self.assertTrue(tm.AnrGuard(f).suppress())
        self.assertEqual(f.file, saved("sigA", True, 3))
        f = FakeAnr()
        f.file = saved(None, True, None)    # legacy file without a signature
        self.assertTrue(tm.AnrGuard(f).has_saved())

    def test_restore_if_rechecks_idleness_under_the_lock(self):
        f = FakeAnr()
        g = tm.AnrGuard(f)
        self.assertTrue(g.suppress())
        self.assertFalse(g.restore_if(lambda: False))
        self.assertTrue(g.suppressed())
        self.assertTrue(g.restore_if(lambda: True))
        self.assertIs(f.dialog, True)

    def test_falls_back_to_pings(self):
        f = FakeAnr(dialog=None)
        g = tm.AnrGuard(f)
        self.assertTrue(g.suppress())
        self.assertTrue(g.suppress())
        self.assertTrue(g.restore())
        self.assertEqual(f.evals, [tm.pings_lua(tm.PINGS_SUPPRESSED), tm.pings_lua(3)])
        self.assertEqual(f.pings, 3)

    def test_failures_change_nothing_unrecorded(self):
        f = FakeAnr()
        f.save_ok = False
        self.assertFalse(tm.AnrGuard(f).suppress())
        self.assertEqual(f.evals, [])
        f = FakeAnr(dialog=None, pings=None)
        self.assertFalse(tm.AnrGuard(f).suppress())
        self.assertEqual((f.evals, f.file), ([], None))
        f = FakeAnr()
        g = tm.AnrGuard(f)
        g.suppress()
        f.eval_ok = False
        self.assertFalse(g.restore())
        self.assertTrue(g.suppressed())
        self.assertIsNotNone(f.file)

    def test_resync_picks_up_cli_suppression(self):
        f = FakeAnr()
        g = tm.AnrGuard(f)
        f.file = saved("sigA", True, None)
        f.dialog = False
        self.assertFalse(g.suppressed())
        g.resync()
        self.assertTrue(g.suppressed())
        f.file = None
        g.resync()
        self.assertFalse(g.suppressed())

    def test_saved_state_is_validated(self):
        self.assertEqual(tm.anr_saved_from_json({"dialog": True, "pings": 99999, "sig": "a/b"}),
                         saved(None, True, None))
        self.assertIsNone(tm.anr_saved_from_json({"dialog": "x", "pings": 0}))
        self.assertEqual(tm.anr_saved_from_json({"pings": 5, "sig": "abc_1"}), saved("abc_1", None, 5))
        s = saved("abc_1", False, 3)
        self.assertEqual(tm.anr_saved_from_json(s), s)
        self.assertEqual(tm.pings_lua(-4), "hl.config({ misc = { anr_missed_pings = 1 } })")
        self.assertEqual(tm.dialog_lua(False), "hl.config({ misc = { enable_anr_dialog = false } })")
        self.assertTrue(tm.safe_command(tm.dialog_lua(True)))

    def test_only_real_anr_dialogs_are_identified(self):
        anr = ["hyprland-dialog", "--title", "Application Not Responding", "--text",
               "An application Chrome - google-chrome is not responding.\nWhat do you want to do with it?",
               "--buttons", "Terminate;Wait"]
        self.assertTrue(tm.is_anr_dialog_cmdline(anr))
        perm = ["hyprland-dialog", "--title", "Permission request", "--text",
                "An application <b>obs</b> is trying to capture your screen.", "--buttons", "Deny;Allow once;Allow"]
        self.assertFalse(tm.is_anr_dialog_cmdline(perm))
        self.assertFalse(tm.is_anr_dialog_cmdline(
            ["hyprland-dialog", "Application Not Responding is not responding", "--buttons", "Wait;Terminate"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(
            ["hyprland-dialog", "--title", "Application Not Responding", "--text", "x is not responding.", "--buttons", "Wait"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(["hyprland-dialog"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(
            ["hyprland-dialog", "--title", "Application Not Responding", "--text", "x is not responding.", "--buttons"]))
        self.assertEqual(tm.parse_cmdline(b"a\0b c\0\0"), ["a", "b c", ""])
        self.assertEqual(tm.parse_cmdline(b"a\0b\0"), ["a", "b"])
        self.assertTrue(tm.environ_has_sig(b"PATH=/bin\0HYPRLAND_INSTANCE_SIGNATURE=abc\0", "abc"))
        self.assertFalse(tm.environ_has_sig(b"HYPRLAND_INSTANCE_SIGNATURE=abcd\0", "abc"))
        self.assertFalse(tm.environ_has_sig(b"XHYPRLAND_INSTANCE_SIGNATURE=abc\0", "abc"))
        # Exact title (or --apptitle), "is not responding." text, and
        # exactly the Wait and Terminate buttons.
        def w(flag, title, text, buttons):
            return tm.is_anr_dialog_cmdline(["hyprland-dialog", flag, title, "--text", text, "--buttons", buttons])
        txt = "An application x is not responding.\nWhat do you want to do with it?"
        self.assertTrue(w("--title", "Application Not Responding", txt, "Wait;Terminate"))
        self.assertTrue(w("--apptitle", "Application Not Responding", txt, "Terminate;Wait"))
        self.assertFalse(w("--title", "Application Not Responding (fake)", txt, "Terminate;Wait"))
        self.assertFalse(w("--title", "x Application Not Responding", txt, "Terminate;Wait"))
        self.assertFalse(w("--title", "Application Not Responding", "x is not responding", "Terminate;Wait"))
        self.assertFalse(w("--title", "Application Not Responding", txt, "Terminate;Wait;Delete files"))
        self.assertFalse(w("--title", "Application Not Responding", txt, "Terminate now;Wait"))
        self.assertFalse(w("--title", "Application Not Responding", txt, "Wait;Wait"))
        self.assertFalse(w("--text", "Application Not Responding", txt, "Terminate;Wait"))
        # A permission prompt is never a sweep candidate, whatever its size.
        files = {"/proc/50/comm": "hyprland-dialog", "/proc/51/comm": "hyprland-dialog",
                 "/proc/50/stat": "50 (hyprland-dialog) S 10 1 1", "/proc/51/stat": "51 (hyprland-dialog) S 10 1 1",
                 "/proc/10/comm": "Hyprland"}
        argv = {"/proc/50/cmdline": "\0".join(anr).encode(), "/proc/51/cmdline": "\0".join(perm).encode(),
                "/proc/50/environ": b"HYPRLAND_INSTANCE_SIGNATURE=cur\0",
                "/proc/51/environ": b"HYPRLAND_INSTANCE_SIGNATURE=cur\0"}
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: files.get(p)), \
                patch.object(tm, "read_kernel", side_effect=lambda p, *a: argv.get(p)), \
                patch.object(tm, "owned_by_us", return_value=True), \
                patch.object(tm, "instance_signature", return_value="cur"):
            self.assertTrue(tm.is_anr_dialog(50))
            self.assertFalse(tm.is_anr_dialog(51))
        # Two Hyprland sessions of one user: the dialog is a child of a
        # process named Hyprland, but of the OTHER compositor. Never ours.
        env2 = {"/proc/50/cmdline": argv["/proc/50/cmdline"], "/proc/50/environ": b"HYPRLAND_INSTANCE_SIGNATURE=other\0"}
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: files.get(p)), \
                patch.object(tm, "read_kernel", side_effect=lambda p, *a: env2.get(p)), \
                patch.object(tm, "owned_by_us", return_value=True), \
                patch.object(tm, "instance_signature", return_value="cur"):
            self.assertFalse(tm.is_anr_dialog(50))
            del env2["/proc/50/environ"]        # unreadable environ: never killed
            self.assertFalse(tm.is_anr_dialog(50))
        self.assertTrue(tm.dialog_session_ok(b"HYPRLAND_INSTANCE_SIGNATURE=sigA_1\0", "sigA_1"))
        self.assertFalse(tm.dialog_session_ok(b"HYPRLAND_INSTANCE_SIGNATURE=sigB_2\0", "sigA_1"))
        self.assertFalse(tm.dialog_session_ok(None, "sigA_1"))
        self.assertFalse(tm.dialog_session_ok(b"HYPRLAND_INSTANCE_SIGNATURE=sigA_1\0", None))
        self.assertFalse(tm.dialog_session_ok(b"HYPRLAND_INSTANCE_SIGNATURE=\0", ""))
        # Another session's ANR dialog (parent not Hyprland, other signature).
        files["/proc/10/comm"] = "bash"
        env = {"/proc/50/cmdline": argv["/proc/50/cmdline"], "/proc/50/environ": b"HYPRLAND_INSTANCE_SIGNATURE=old\0"}
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: files.get(p)), \
                patch.object(tm, "read_kernel", side_effect=lambda p, *a: env.get(p)), \
                patch.object(tm, "owned_by_us", return_value=True), \
                patch.object(tm, "instance_signature", return_value="cur"):
            self.assertFalse(tm.is_anr_dialog(50))
            env["/proc/50/environ"] = b"HYPRLAND_INSTANCE_SIGNATURE=cur\0"
            self.assertTrue(tm.is_anr_dialog(50))

    def test_grace_window(self):
        p = tm.AnrPolicy()
        self.assertFalse(p.want(False, 0))
        self.assertTrue(tm.anr_busy("elevated", False, False))
        self.assertTrue(tm.anr_busy("calm", True, False))
        self.assertTrue(tm.anr_busy("calm", False, True))
        self.assertFalse(tm.anr_busy("calm", False, False))
        self.assertTrue(p.want(True, 1))
        self.assertTrue(p.want(False, 2))
        self.assertTrue(p.want(False, 30))
        self.assertFalse(p.want(False, 31))
        self.assertTrue(p.want(True, 40))
        self.assertTrue(p.want(False, 69))
        self.assertFalse(p.want(False, 71))

    def test_dialog_selection_and_escalation(self):
        rows = [(100, 7, "hyprland-dialog", 1000, 20 * 1024), (101, 8, "hyprland-dialog", 0, 20 * 1024),
                (102, 9, "chrome", 1000, 20 * 1024), (103, 0, "hyprland-dialog", 1000, 20 * 1024),
                (104, 9, "hyprland-dialog", 1000, 300 * 1024)]
        ds = tm.select_dialogs(rows, 1000)
        self.assertEqual([d[0] for d in ds], [100, 104])
        r = tm.DialogReaper()
        sigs = lambda v: [(d[0], s) for d, s in v]
        T, K = tm.signal.SIGTERM, tm.signal.SIGKILL
        self.assertEqual(sigs(r.plan(ds, 0)), [(100, T), (104, K)])
        self.assertEqual(sigs(r.plan(ds[:1], 1)), [])
        self.assertEqual(sigs(r.plan(ds[:1], 2)), [(100, K)])
        self.assertEqual(sigs(r.plan([(100, 99, 1)], 3)), [(100, T)])

    def test_signal_dialog_reverifies_on_the_pinned_process(self):
        fd = unittest.mock.Mock()
        with patch.object(tm, "pin", return_value=fd), patch.object(tm, "start_time", return_value=7), \
                patch.object(tm, "is_anr_dialog", return_value=True):
            fd.signal.return_value = True
            self.assertTrue(tm.signal_dialog((100, 7, 1), tm.signal.SIGTERM))
            fd.signal.assert_called_once_with(tm.signal.SIGTERM)
        # Re-verified AFTER the pin: a reused pid or a dialog that is no
        # longer (or never was) this session's ANR dialog is not signalled.
        for st_, real in ((8, True), (7, False)):
            fd = unittest.mock.Mock()
            with patch.object(tm, "pin", return_value=fd), patch.object(tm, "start_time", return_value=st_), \
                    patch.object(tm, "is_anr_dialog", return_value=real):
                self.assertFalse(tm.signal_dialog((100, 7, 1), tm.signal.SIGKILL))
                fd.signal.assert_not_called()


R = [100, 100, 800, 600]
SHELL = 7


def win(addr, ws, floating, fhid, r, **kw):
    c = {"address": addr, "pid": 100, "initial_title": "x", "x": r[0], "y": r[1], "w": r[2], "h": r[3],
         "ws": ws, "floating": floating, "pinned": False, "mapped": True, "hidden": False, "fhid": fhid,
         "fullscreen": False}
    c.update(kw)
    return c


def veil(addr, target, ws, r, **kw):
    v = win(addr, ws, True, 50, r, pid=SHELL)
    v["initial_title"] = "tm-veil:" + target
    v.update(kw)
    return v


def all_frozen(cs):
    """Every veil target counts as frozen."""
    return {tm._veil_target(c) for c in cs} - {None}


def plan(cs, vis, prev, force):
    cmds, nxt, placed = tm.plan_veil_sync(cs, vis, prev, force, {SHELL}, all_frozen(cs))
    return cmds, nxt, sorted(placed)


def geo(v, ws, rect):
    return {"veil": v, "ws": ws, "rect": list(rect)}


def z(addr, mode):
    return tm.veil_cmd_z(addr, mode)


def empty():
    return {"geo": {}, "zsig": {}}


class VeilSync(unittest.TestCase):
    def test_buried_floating_window_restacks_without_focus_change(self):
        misplaced = [win("0xc", 1, True, 2, R), win("0xt", 1, True, 1, [50, 50, 300, 300]),
                     win("0xg", 1, True, 0, [60, 60, 300, 300]), veil("0xv", "0xc", 1, R)]
        cmds, nxt, placed = plan(misplaced, [1], empty(), False)
        self.assertEqual(cmds, [z("0xv", "top"), z("0xt", "top"), z("0xg", "top")])
        self.assertEqual(placed, [])
        # Still misplaced -> self-heals even without --force-z.
        self.assertEqual(plan(misplaced, [1], nxt, False)[0],
                         [z("0xv", "top"), z("0xt", "top"), z("0xg", "top")])
        stacked = [win("0xc", 1, True, 2, R), veil("0xv", "0xc", 1, R),
                   win("0xt", 1, True, 1, [50, 50, 300, 300]), win("0xg", 1, True, 0, [60, 60, 300, 300])]
        again, nxt2, placed2 = plan(stacked, [1], nxt, False)
        self.assertEqual(again, [])
        self.assertEqual(placed2, ["0xc"])
        forced = plan(stacked, [1], nxt2, True)[0]
        self.assertEqual(len(forced), 3)
        self.assertTrue(all("focus" not in c for c in forced))

    def test_buried_window_focused_via_follow_mouse_never_raises_veil_over_front_window(self):
        # Chrome (0xc) is behind T3Code (0xt) in m_windows, yet holds fhid=0.
        misplaced = [win("0xc", 1, True, 0, R), win("0xt", 1, True, 1, [50, 50, 300, 300]),
                     veil("0xv", "0xc", 1, R)]
        cmds, _, placed = plan(misplaced, [1], empty(), False)
        self.assertEqual(cmds, [z("0xv", "top"), z("0xt", "top")])
        self.assertEqual(placed, [])
        stacked = [win("0xc", 1, True, 0, R), veil("0xv", "0xc", 1, R),
                   win("0xt", 1, True, 1, [50, 50, 300, 300])]
        steady, _, placed_ok = plan(stacked, [1], empty(), False)
        self.assertEqual(steady, [])
        self.assertEqual(placed_ok, ["0xc"])

    def test_tiled_veils_go_under_every_floating_window(self):
        cs = [win("0xa", 2, False, 3, R), win("0xf", 2, True, 0, [10, 10, 200, 200]), veil("0xva", "0xa", 2, R)]
        cmds, _, placed = plan(cs, [2], empty(), False)
        self.assertEqual(cmds, [z("0xva", "bottom")])
        self.assertEqual(placed, [])
        settled = [veil("0xva", "0xa", 2, R), win("0xa", 2, False, 3, R), win("0xf", 2, True, 0, [10, 10, 200, 200])]
        cmds2, _, placed2 = plan(settled, [2], empty(), False)
        self.assertEqual((cmds2, placed2), ([], ["0xa"]))

    def test_interleaved_frozen_windows(self):
        cs = [win("0xa", 1, True, 3, R), win("0xb", 1, True, 2, R), win("0xc", 1, True, 1, R),
              win("0xd", 1, True, 0, R), veil("0x1a", "0xa", 1, R), veil("0x1c", "0xc", 1, R)]
        self.assertEqual(plan(cs, [1], empty(), False)[0],
                         [z("0x1a", "top"), z("0xb", "top"), z("0xc", "top"), z("0x1c", "top"), z("0xd", "top")])
        cs = [win("0xb", 1, True, 1, R), win("0xa", 1, True, 0, R), veil("0x1a", "0xa", 1, R)]
        self.assertEqual(plan(cs, [1], empty(), False)[0], [])
        raised = [win("0xb", 1, True, 1, R), veil("0x1a", "0xa", 1, R), win("0xa", 1, True, 0, R)]
        self.assertEqual(plan(raised, [1], empty(), False)[0], [z("0x1a", "top")])

    def test_hidden_workspaces_and_fullscreen_are_not_stacked(self):
        cs = [win("0xa", 3, True, 0, R), veil("0x1a", "0xa", 3, R)]
        cmds, nxt, _ = plan(cs, [1], empty(), True)
        self.assertEqual((cmds, nxt["zsig"]), ([], {}))
        fs = win("0xf", 1, False, 0, [0, 0, 1920, 1080], fullscreen=True)
        cs = [fs, win("0xa", 1, True, 1, R), veil("0x1a", "0xa", 1, R)]
        self.assertEqual(plan(cs, [1], empty(), True)[0], [])
        # When the fullscreen window itself is frozen, its veil sits on top.
        self.assertEqual(plan([fs, veil("0x1f", "0xf", 1, [0, 0, 1920, 1080])], [1], empty(), True)[0],
                         [z("0x1f", "top")])

    def test_maximized_is_not_fullscreen(self):
        raw = [{"address": "0xe1", "pid": 5, "at": [0, 0], "size": [1920, 1080], "workspace": {"id": 1}, "fullscreen": 1},
               {"address": "0xf", "pid": 6, "at": [0, 0], "size": [1920, 1080], "workspace": {"id": 1}, "fullscreen": 2},
               {"address": "0xb", "pid": 6, "at": [0, 0], "size": [1920, 1080], "workspace": {"id": 1}, "fullscreen": True},
               {"address": "0xe2", "pid": 6, "at": [0, 0], "size": [1920, 1080], "workspace": {"id": 1}, "fullscreen": 0}]
        cs = tm.parse_veil_clients(raw)
        self.assertEqual([c["fullscreen"] for c in cs], [False, True, True, False])
        # A MAXIMIZED unfrozen window does not hide the floating veil's stack.
        mx = win("0xe1", 1, False, 0, [0, 0, 1920, 1080], fullscreen=cs[0]["fullscreen"])
        cs = [mx, win("0xa", 1, True, 2, R), win("0xb", 1, True, 1, R), veil("0x1a", "0xa", 1, R)]
        self.assertEqual(plan(cs, [1], empty(), True)[0], [z("0x1a", "top"), z("0xb", "top")])

    def test_veil_follows_window_workspace_and_pin(self):
        rw = win("0xa", 4, True, 0, [300, 200, 640, 480])
        v = veil("0x1a", "0xa", 1, [0, 0, 100, 100])
        cmds, nxt, placed = plan([rw, v], [], empty(), False)
        self.assertEqual(cmds, [tm.veil_cmd_workspace("0x1a", 4), tm.veil_cmd_resize("0x1a", 640, 480),
                                tm.veil_cmd_move("0x1a", 300, 200)])
        self.assertEqual(nxt["geo"]["0xa"], geo("0x1a", 4, [300, 200, 640, 480]))
        self.assertEqual(placed, [])
        # Pinned window: pin the veil; not placed until the veil is pinned too.
        pinned = dict(rw, pinned=True)
        v2 = veil("0x1a", "0xa", 1, [300, 200, 640, 480])
        cmds, _, placed = plan([pinned, v2], [], empty(), False)
        self.assertEqual(cmds, [tm.veil_cmd_pin("0x1a")])
        self.assertEqual(placed, [])
        self.assertEqual(plan([pinned, dict(v2, pinned=True)], [], empty(), False)[2], ["0xa"])
        cmds, _, placed = plan([rw, veil("0x1a", "0xa", 4, [301, 200, 640, 480])], [], empty(), False)
        self.assertEqual((cmds, placed), ([], ["0xa"]))

    def test_placement_needs_the_same_workspace_and_pin(self):
        rw = win("0xa", 2, True, 0, R)
        self.assertEqual(tm.placed_veils([rw, veil("0x1a", "0xa", 5, R)], {SHELL}, {"0xa"}), {})
        self.assertEqual(tm.placed_veils([rw, veil("0x1a", "0xa", 2, R, pinned=True)], {SHELL}, {"0xa"}), {})
        self.assertEqual(tm.placed_veils([rw, veil("0x1a", "0xa", 2, R)], {SHELL}, {"0xa"}), {"0xa": "0x1a"})

    def test_placed_never_lists_unauthenticated_or_unfrozen_targets(self):
        rw, v = win("0xa", 1, True, 0, R), veil("0x1a", "0xa", 1, R)
        self.assertEqual(len(tm.placed_veils([rw, v], {SHELL}, {"0xa"})), 1)
        self.assertEqual(tm.placed_veils([rw, v], {SHELL}, set()), {}, "resumed target: never placed")
        self.assertEqual(tm.plan_veil_sync([rw, v], [1], empty(), False, {SHELL}, set())[2], {})
        self.assertEqual(tm.placed_veils([rw, veil("0x1a", "0xa", 1, R, pid=4242)], {SHELL}, {"0xa"}), {})

    def test_veil_follows_a_window_into_a_special_workspace(self):
        cs = tm.parse_veil_clients([
            {"address": "0xa", "pid": 100, "at": [300, 200], "size": [640, 480],
             "workspace": {"id": -98, "name": "special:magic"}, "floating": True},
            {"address": "0xb", "pid": 100, "at": [0, 0], "size": [1, 1],
             "workspace": {"id": -97, "name": 'special:a" }) os.exit() --'}},
            {"address": "0x1a", "pid": SHELL, "initialTitle": "tm-veil:0xa", "at": [300, 200], "size": [640, 480],
             "workspace": {"id": 1, "name": "1"}, "floating": True}])
        self.assertEqual([c["ws_name"] for c in cs], ["special:magic", "", ""])
        cmds = plan([cs[0], cs[2]], [], empty(), False)[0]
        self.assertEqual(cmds, ['dispatch hl.dsp.window.move({ workspace = "special:magic", follow = false, '
                                'window = "address:0x1a" })'])
        self.assertTrue(all(tm.safe_command(c) for c in cmds))
        self.assertEqual(plan([dict(cs[0], ws_name=""), cs[2]], [], empty(), False)[0], [])
        for ok in ("special:magic", "special:a.b_c-1"):
            self.assertTrue(tm.valid_special_ws(ok), ok)
        for bad in ("special:", "magic", "special:a b", 'special:a"', "special:é", "special:" + "x" * 70, None):
            self.assertFalse(tm.valid_special_ws(bad), bad)

    def test_failed_forced_restack_is_retried_by_the_next_normal_sync(self):
        cs = [win("0xc", 1, True, 2, R), win("0xt", 1, True, 1, [50, 50, 300, 300]), veil("0xv", "0xc", 1, R)]
        frozen = {"0xc"}
        first = tm.plan_veil_sync_full(cs, [1], empty(), False, {SHELL}, frozen)
        self.assertTrue(first["cmds"])
        enforced = first["next"]
        forced = tm.plan_veil_sync_full(cs, [1], enforced, True, {SHELL}, frozen)
        self.assertTrue(forced["cmds"])
        self.assertEqual(forced["restacked"], [1])
        kept = tm.state_after_failed_batch(enforced, forced["restacked"])
        self.assertNotIn(1, kept["zsig"])
        self.assertEqual(kept["geo"], enforced["geo"])
        self.assertTrue(tm.plan_veil_sync_full(cs, [1], kept, False, {SHELL}, frozen)["cmds"])
        stacked = [win("0xc", 1, True, 2, R), veil("0xv", "0xc", 1, R), win("0xt", 1, True, 1, [50, 50, 300, 300])]
        self.assertFalse(tm.plan_veil_sync_full(stacked, [1], enforced, False, {SHELL}, frozen)["cmds"])
        # cmd_veil_sync: the failed forced batch saves the invalidated state.
        raw = [{"address": "0xc", "pid": 100, "at": R[:2], "size": R[2:], "workspace": {"id": 1},
                "floating": True, "focusHistoryID": 2},
               {"address": "0xt", "pid": 100, "at": [50, 50], "size": [300, 300], "workspace": {"id": 1},
                "floating": True, "focusHistoryID": 1},
               {"address": "0xv", "pid": SHELL, "initialTitle": "tm-veil:0xc", "at": R[:2], "size": R[2:],
                "workspace": {"id": 1}, "floating": True, "focusHistoryID": 50}]
        rt = unittest.mock.Mock()
        with patch.object(tm, "hypr_query",
                          side_effect=lambda q: raw if q == "clients" else [{"activeWorkspace": {"id": 1}}]), \
                patch.object(tm, "shell_pids", return_value={SHELL}), \
                patch.object(tm, "frozen_window_addrs", return_value={"0xc"}), \
                patch.object(tm, "read_json", return_value=tm.veil_state_to_json(enforced)), \
                patch.object(tm, "runtime", return_value=rt), \
                patch.object(tm, "hypr_batch", return_value=False), \
                patch.object(tm, "out"):
            tm.cmd_veil_sync(True)
        saved = tm.json.loads(rt.write_atomic.call_args[0][1])
        self.assertNotIn("1", saved["zsig"])

    def test_dragging_the_veil_moves_a_floating_window(self):
        prev = {"geo": {"0xa": geo("0x1a", 1, R)}, "zsig": {}}
        rw = win("0xa", 1, True, 0, R)
        v = veil("0x1a", "0xa", 1, [400, 300, 800, 600])
        cmds, nxt, _ = plan([rw, v], [], prev, False)
        self.assertEqual(cmds, [tm.veil_cmd_resize("0xa", 800, 600), tm.veil_cmd_move("0xa", 400, 300)])
        self.assertEqual(nxt["geo"]["0xa"], geo("0x1a", 1, [400, 300, 800, 600]))
        cmds = plan([dict(rw, floating=False), v], [], prev, False)[0]
        self.assertEqual(cmds, [tm.veil_cmd_resize("0x1a", 800, 600), tm.veil_cmd_move("0x1a", 100, 100)])
        cmds = plan([win("0xa", 1, True, 0, [10, 10, 800, 600]), v], [], prev, False)[0]
        self.assertEqual(cmds, [tm.veil_cmd_resize("0x1a", 800, 600), tm.veil_cmd_move("0x1a", 10, 10)])
        cmds = plan([rw, v], [], empty(), False)[0]
        self.assertEqual(cmds, [tm.veil_cmd_resize("0x1a", 800, 600), tm.veil_cmd_move("0x1a", 100, 100)])

    def test_a_replaced_veil_never_drags_the_window(self):
        prev = {"geo": {"0xa": geo("0x1a", 1, R)}, "zsig": {}}
        rw = win("0xa", 1, True, 0, R)
        cmds, nxt, _ = plan([rw, veil("0x2b", "0xa", 1, [0, 0, 300, 200])], [], prev, False)
        self.assertEqual(cmds, [tm.veil_cmd_resize("0x2b", 800, 600), tm.veil_cmd_move("0x2b", 100, 100)])
        self.assertEqual(nxt["geo"]["0xa"], geo("0x2b", 1, R))
        cmds = plan([rw, veil("0x1a", "0xa", 3, [400, 300, 800, 600])], [], prev, False)[0]
        self.assertFalse(any('address:0xa"' in c for c in cmds), cmds)
        prev2 = {"geo": {"0xa": geo("0x1a", 2, R)}, "zsig": {}}
        cmds = plan([rw, veil("0x1a", "0xa", 1, [400, 300, 800, 600])], [], prev2, False)[0]
        self.assertFalse(any('address:0xa"' in c for c in cmds), cmds)

    def test_only_shell_veils_over_frozen_windows_count(self):
        rw = win("0xa", 1, True, 0, [0, 0, 10, 10])
        fake = veil("0x1a", "0xa", 1, R, pid=4242)
        cmds, _, placed = tm.plan_veil_sync([rw, fake], [1], empty(), True, {SHELL}, {"0xa"})
        self.assertEqual((cmds, placed), ([], {}))
        v = veil("0x1a", "0xa", 1, R)
        cmds, nxt, _ = tm.plan_veil_sync([rw, v], [1], empty(), True, {SHELL}, set())
        self.assertEqual((cmds, nxt["geo"]), ([], {}))
        self.assertTrue(tm.plan_veil_sync([rw, v], [1], empty(), True, {SHELL}, {"0xa"})[0])
        # Shell ownership: comm (or exe) quickshell/qs AND our uid.
        comms = {"/proc/7/comm": "quickshell", "/proc/8/comm": "chrome", "/proc/9/comm": "renamed"}
        with patch.object(tm, "owned_by_us", return_value=True), \
                patch.object(tm, "read_trim", side_effect=lambda p, *a: comms.get(p)), \
                patch.object(tm.os, "readlink",
                             side_effect=lambda p: "/usr/bin/qs (deleted)" if p == "/proc/9/exe" else "/usr/bin/chrome"):
            self.assertTrue(tm.is_shell_veil_owner(7))
            self.assertFalse(tm.is_shell_veil_owner(8))
            self.assertTrue(tm.is_shell_veil_owner(9), "qs by executable")
            self.assertFalse(tm.is_shell_veil_owner(1))
        with patch.object(tm, "owned_by_us", return_value=False), \
                patch.object(tm, "read_trim", return_value="quickshell"):
            self.assertFalse(tm.is_shell_veil_owner(7))

    def test_truncated_restacks_are_not_committed(self):
        cs = [win("0x%x" % (0x1000 + i), 1, True, 400 - i, R) for i in range(400)]
        cs += [veil("0x%x" % (0x9000 + i), "0x%x" % (0x1000 + 2 * i), 1, R) for i in range(200)]
        cmds, nxt, _ = plan(cs, [1], empty(), False)
        self.assertEqual(len(cmds), tm.VEIL_MAX_COMMANDS)
        self.assertNotIn(1, nxt["zsig"], "a truncated workspace must be retried")
        self.assertTrue(plan(cs, [1], nxt, False)[0])

    def test_failed_batch_keeps_the_previous_state(self):
        prev = {"geo": {"0xa": geo("0x1a", 1, R)}, "zsig": {}}
        raw = [{"address": "0xa", "pid": 100, "at": R[:2], "size": R[2:], "workspace": {"id": 1}, "floating": True},
               {"address": "0x1a", "pid": SHELL, "initialTitle": "tm-veil:0xa", "at": [400, 300],
                "size": [800, 600], "workspace": {"id": 1}, "floating": True}]
        rt = unittest.mock.Mock()
        outs = []
        with patch.object(tm, "hypr_query", side_effect=lambda q: raw if q == "clients" else []), \
                patch.object(tm, "shell_pids", return_value={SHELL}), \
                patch.object(tm, "frozen_window_addrs", return_value={"0xa"}), \
                patch.object(tm, "read_json", return_value=tm.veil_state_to_json(prev)), \
                patch.object(tm, "runtime", return_value=rt), \
                patch.object(tm, "hypr_batch", return_value=False), \
                patch.object(tm, "out", side_effect=outs.append):
            tm.cmd_veil_sync(False)
        rt.write_atomic.assert_not_called()
        self.assertEqual(set(outs[0]), {"placed", "placed_veils", "commands"})
        self.assertEqual(outs[0]["commands"], 2)

    def test_signature_changes_with_zorder_and_new_veils(self):
        base = [win("0xc", 1, True, 1, R), veil("0xv", "0xc", 1, R), win("0xt", 1, True, 0, R)]
        cmds0, s1, _ = plan(base, [1], empty(), False)
        self.assertEqual(cmds0, [])
        raised = [veil("0xv", "0xc", 1, R), win("0xt", 1, True, 1, R), win("0xc", 1, True, 0, R)]
        self.assertEqual(plan(raised, [1], s1, False)[0], [z("0xv", "top")])
        renewed = [win("0xc", 1, True, 1, R), win("0xt", 1, True, 0, R), veil("0xw", "0xc", 1, R)]
        self.assertEqual(plan(renewed, [1], s1, False)[0], [z("0xw", "top"), z("0xt", "top")])

    def test_hostile_titles_and_bad_addresses_are_ignored(self):
        v = veil("0x1a", "0xa", 1, R)
        v["initial_title"] = 'tm-veil:0xa" }) os.exit() --'
        cmds, _, placed = plan([win("0xa", 1, True, 0, [0, 0, 10, 10]), v], [1], empty(), True)
        self.assertEqual((cmds, placed), ([], []))
        cs = tm.parse_veil_clients([
            {"address": "0xzz", "at": [0, 0], "size": [1, 1]},
            {"address": "0xab", "pid": 7, "initialTitle": "tm-veil:0xcd", "at": [1, 2], "size": [3, 4],
             "workspace": {"id": 5}, "floating": True, "pinned": False, "mapped": True, "hidden": False,
             "focusHistoryID": 2, "fullscreen": 0}])
        self.assertEqual(len(cs), 1)
        self.assertEqual((cs[0]["x"], cs[0]["y"], cs[0]["w"], cs[0]["h"]), (1, 2, 3, 4))
        self.assertEqual((cs[0]["ws"], cs[0]["floating"], cs[0]["fhid"], cs[0]["fullscreen"], cs[0]["pid"]),
                         (5, True, 2, False, 7))
        for c in plan(cs, [5], empty(), True)[0]:
            self.assertTrue(tm.safe_command(c))

    def test_state_roundtrip_is_validated(self):
        st = {"geo": {"0xa": geo("0x1a", 3, [1, 2, 3, 4])}, "zsig": {-98: "t:|f:"}}
        self.assertEqual(tm.veil_state_from_json(tm.veil_state_to_json(st)), st)
        bad = {"geo": {"nope": geo("0x1", 1, [1, 2, 3, 4]), "0xb": [1, 2, 3, 4],
                       "0xc": geo("bad", 1, [1, 2, 3, 4])}, "zsig": {"x": "y"}}
        self.assertEqual(tm.veil_state_from_json(bad), empty())
        mons = [{"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}},
                {"activeWorkspace": {"id": 2}, "specialWorkspace": {"id": -98}}]
        self.assertEqual(tm.parse_visible_ws(mons), [1, 2, -98])

    def test_command_strings_match_the_rust_engine(self):
        # Byte-for-byte the strings veil.rs builds (cmd_* there).
        self.assertEqual(tm.veil_cmd_move("0xa", 1, -2),
                         'dispatch hl.dsp.window.move({ x = 1, y = -2, window = "address:0xa" })')
        self.assertEqual(tm.veil_cmd_resize("0xa", 0, 5),
                         'dispatch hl.dsp.window.resize({ window = "address:0xa", x = 1, y = 5 })')
        self.assertEqual(tm.veil_cmd_workspace("0xa", 3),
                         'dispatch hl.dsp.window.move({ workspace = "3", follow = false, window = "address:0xa" })')
        self.assertEqual(tm.veil_cmd_pin("0xa"), 'dispatch hl.dsp.window.pin({ window = "address:0xa" })')
        self.assertEqual(tm.veil_cmd_z("0xa", "bottom"),
                         'dispatch hl.dsp.window.alter_zorder({ mode = "bottom", window = "address:0xa" })')
        self.assertEqual(tm.veil_cmd_move("0xa", 10 ** 9, 0),
                         'dispatch hl.dsp.window.move({ x = 1000000, y = 0, window = "address:0xa" })')


class SignoffBlockers(unittest.TestCase):
    def test_unreadable_markers_fail_closed_without_overwriting(self):
        rt = tm.runtime()
        self.assertIsNotNone(rt)
        try:
            self.assertTrue(rt.write_atomic(tm.MARKER, b"{not valid json"))
            self.assertIsNone(tm.marker_load_opt())
            self.assertFalse(tm.nothing_frozen())
            self.assertFalse(tm.marker_add_pid(4242, 99))
            self.assertFalse(tm.marker_add_scope(tm.user_root() + "/app.slice/a.scope"))
            # Original corrupt bytes are untouched (never overwritten with empty).
            self.assertEqual(rt.read_string(tm.MARKER), "{not valid json")
            # Structurally corrupt JSON object (wrong field types, missing scopes
            # with dangling high/scope_gen, or generation > u64::MAX) fails closed.
            cg = tm.user_root() + "/app.slice/a.scope"
            for bad in (
                b'{"pids":{"bad":1},"scopes":{"bad":1}}',
                ('{"pids":[],"high":{"%s":{"orig":"max","wrote":1}},"scope_gen":{"%s":1}}' % (cg, cg)).encode(),
                ('{"pids":[],"scopes":[],"high":{"%s":{"orig":"max","wrote":1}},"scope_gen":{"%s":1}}' % (cg, cg)).encode(),
                ('{"pids":[],"scopes":["%s"],"gen":%d}' % (cg, (1 << 64) + 5)).encode(),
                ('{"pids":[[1,1]],"scopes":[],"pid_gen":{"%s":1}}' % ("9" * 5000)).encode(),
            ):
                self.assertTrue(rt.write_atomic(tm.MARKER, bad))
                self.assertIsNone(tm.marker_load_opt(), bad)
                self.assertFalse(tm.nothing_frozen(), bad)
                self.assertFalse(tm.marker_add_pid(4242, 99), bad)
                self.assertEqual(rt.read_string(tm.MARKER), bad.decode())
            # Leading zeros normalizing to a valid u64 never raise ValueError either.
            self.assertEqual(tm._parse_u64_str("0" * 5000 + "42"), 42)
            self.assertIsNone(tm._parse_u64_str("9" * 5000))
            self.assertEqual(tm.marker_parse({"pids": [[42, 1]], "scopes": [], "pid_gen": {"9" * 5000: 1}})["pid_gen"], {})
        finally:
            rt.remove(tm.MARKER)

    def test_marker_oversize_write_is_rejected_before_exceeding_read_cap(self):
        rt = tm.runtime()
        self.assertIsNotNone(rt)
        try:
            huge = tm.marker_parse({})
            pad = "a" * 380
            huge["scopes"] = ["%s/app.slice/s-%04d-%s.scope" % (tm.user_root(), i, pad) for i in range(2600)]
            self.assertGreater(len(tm.json.dumps(tm.marker_json(huge), separators=(",", ":")).encode()), tm.READ_CAP)
            self.assertFalse(tm.marker_store(huge))
        finally:
            rt.remove(tm.MARKER)

    def test_marker_capacity_rejects_overflow_instead_of_dropping(self):
        rt = tm.runtime()
        self.assertIsNotNone(rt)
        try:
            full = tm.marker_parse({})
            full["pids"] = [(i + 100, 1) for i in range(tm.MARKER_CAP)]
            full["scopes"] = ["%s/app.slice/s%d.scope" % (tm.user_root(), i) for i in range(tm.MARKER_CAP)]
            self.assertTrue(tm.marker_store(full))
            self.assertIsNone(tm.marker_add_pid_gen(999999, 1))
            self.assertIsNone(tm.marker_add_scope_gen(tm.user_root() + "/app.slice/overflow.scope"))
            # Updating an existing entry still succeeds and bumps generation.
            self.assertIsNotNone(tm.marker_add_pid_gen(100, 2))
            self.assertIsNotNone(tm.marker_add_scope_gen(full["scopes"][0]))
        finally:
            rt.remove(tm.MARKER)

    def test_classify_pid_pair_catches_sigstop_between_stat_and_status(self):
        stat_s = "9 (app) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"
        stat_t = "9 (app) T 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"
        status_clear = "Name:\tapp\nState:\tS (sleeping)\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\n"
        status_t = "Name:\tapp\nState:\tT (stopped)\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\n"
        # SIGSTOP arrived and transitioned process to T between stat1 (S) and status/stat2 (T).
        self.assertEqual(tm.classify_pid_pair(stat_s, False, status_t, stat_s, 777), tm.SEEN_STOPPED)
        self.assertEqual(tm.classify_pid_pair(stat_s, False, status_clear, stat_t, 777), tm.SEEN_STOPPED)
        # Only when stat1, status, and stat2 all confirm running (with no pending SIGSTOP) is it SEEN_RUNNING.
        self.assertEqual(tm.classify_pid_pair(stat_s, False, status_clear, stat_s, 777), tm.SEEN_RUNNING)
        # Disappearing on stat2 without proc_gone is SEEN_UNKNOWN; with proc_gone is SEEN_GONE.
        self.assertEqual(tm.classify_pid_pair(stat_s, False, status_clear, None, 777), tm.SEEN_UNKNOWN)
        self.assertEqual(tm.classify_pid_pair(stat_s, True, status_clear, None, 777), tm.SEEN_GONE)

    def test_resume_owned_intersects_marker_and_respects_pause_generation(self):
        cg = tm.user_root() + "/app.slice/a.scope"
        owned = tm.AutoPause("app", 100, ([], []), ([(50, 7)], [cg]),
                             {"scope_gen": {cg: 1}, "pid_gen": {50: 2}})
        # 1. Manually thawed & manually re-frozen later (bumped generation): untouched!
        refrozen = tm.marker_parse({"pids": [[50, 7]], "scopes": [cg], "high": {},
                                    "gen": 4, "scope_gen": {cg: 3}, "pid_gen": {50: 4}})
        touched = []
        s, p = tm.resume_owned(owned, refrozen, lambda c: touched.append(("s", c)) or True,
                               lambda pid, st: touched.append(("p", pid)) or True)
        self.assertEqual((s, p, touched, owned.scopes, owned.pids), ([], [], [], [], []))
        # 2. Already absent from frozen.json: untouched!
        owned2 = tm.AutoPause("app", 100, ([], []), ([(50, 7)], [cg]),
                              {"scope_gen": {cg: 1}, "pid_gen": {50: 2}})
        s2, p2 = tm.resume_owned(owned2, tm.marker_parse({}), lambda c: touched.append(("s", c)) or True,
                                 lambda pid, st: touched.append(("p", pid)) or True)
        self.assertEqual((s2, p2, touched), ([], [], []))
        # 3. Matching generation still owned: thawed and resumed!
        owned3 = tm.AutoPause("app", 100, ([], []), ([(50, 7)], [cg]),
                              {"scope_gen": {cg: 1}, "pid_gen": {50: 2}})
        same = tm.marker_parse({"pids": [[50, 7]], "scopes": [cg], "high": {},
                                "gen": 2, "scope_gen": {cg: 1}, "pid_gen": {50: 2}})
        s3, p3 = tm.resume_owned(owned3, same, lambda c: touched.append(("s", c)) or True,
                                 lambda pid, st: touched.append(("p", pid)) or True)
        self.assertEqual((s3, p3, touched), ([cg], [(50, 7)], [("s", cg), ("p", 50)]))

    def test_veto_checks_ancestor_descendant_overlap_unreadable_markers_and_large_client_list(self):
        parent = tm.user_root() + "/app.slice/a.scope"
        child = parent + "/worker"
        self.assertTrue(tm.cg_overlaps(parent, child))
        self.assertTrue(tm.cg_overlaps(child, parent))
        # Candidate is parent while child is already marked -> vetoed.
        f1 = tm.veto_facts(1, None, set(), [], [child], markers_ok=True)
        aff1 = tm.affected_set([10], [(parent, [10])])
        self.assertEqual(tm.candidate_veto("app", aff1, lambda p: "app", lambda p: False, f1, lambda c: False),
                         "already frozen")
        # Candidate is child while parent is already marked -> vetoed.
        f2 = tm.veto_facts(1, None, set(), [], [parent], markers_ok=True)
        aff2 = tm.affected_set([10], [(child, [10])])
        self.assertEqual(tm.candidate_veto("app", aff2, lambda p: "app", lambda p: False, f2, lambda c: False),
                         "already frozen")
        # Windowed PID selected for SIGSTOP (no candidate scopes) inside marked parent/worker -> vetoed.
        aff_pid = tm.affected_set([10], [])
        self.assertEqual(
            tm.candidate_veto("app", aff_pid, lambda p: "app", lambda p: False, f2, lambda c: False,
                              cg_of=lambda p: child),
            "already frozen",
        )
        # Unreadable frozen.json -> vetoed.
        f3 = tm.veto_facts(1, None, set(), [], [], markers_ok=False)
        self.assertEqual(tm.candidate_veto("app", aff1, lambda p: "app", lambda p: False, f3, lambda c: False),
                         "markers unreadable")
        # Complete client PIDs without the 1024-entry truncation cap.
        raw = [{"pid": i + 10} for i in range(1200)]
        pids = tm.all_client_pids_from(raw)
        self.assertEqual(len(pids), 1200)
        self.assertIn(1209, pids)

    def test_reaper_rejects_conflicting_duplicate_flags_and_accepts_equals_syntax(self):
        base = ["hyprland-dialog", "--title", "Application Not Responding",
                "--text", "An application Foo - foo is not responding.",
                "--buttons", "Wait;Terminate"]
        self.assertTrue(tm.is_anr_dialog_cmdline(base))
        # --flag=value form works.
        eq = ["hyprland-dialog", "--title=Application Not Responding",
              "--text=An application Foo - foo is not responding.",
              "--buttons=Terminate;Wait"]
        self.assertTrue(tm.is_anr_dialog_cmdline(eq))
        # Conflicting duplicate flags (spoofed or last-wins override) are rejected!
        self.assertFalse(tm.is_anr_dialog_cmdline(base + ["--buttons", "Cancel"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(base + ["--apptitle", "Permission request"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(base + ["--title=Other"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(base + ["--text=Allow screencast?"]))
        self.assertFalse(tm.is_anr_dialog_cmdline(base + ["--text", "An application Other - other is not responding."]))
        # Over-cap cmdline is rejected rather than silently truncated.
        with tempfile.TemporaryDirectory() as d:
            p = os.path.join(d, "cmdline")
            with open(p, "wb") as f:
                f.write(b"x" * 128)
            self.assertIsNotNone(tm.read_kernel_exact(p, 128))
            self.assertIsNone(tm.read_kernel_exact(p, 127))

    def test_partial_focus_reply_is_unknown_not_empty(self):
        self.assertIs(tm.parse_focus({}), tm.FOCUS_EMPTY)
        self.assertIs(tm.parse_focus({"address": "", "pid": 0, "class": ""}), tm.FOCUS_EMPTY)
        self.assertIs(tm.parse_focus({"class": "app"}), tm.FOCUS_UNKNOWN)
        self.assertIs(tm.parse_focus({"address": "0x1234"}), tm.FOCUS_UNKNOWN)
        self.assertEqual(tm.parse_focus({"pid": 42}), 42)

    def test_veil_reveal_requires_completed_freeze_and_recomputes_confirmation_snapshot(self):
        cg = tm.user_root() + "/app.slice/a.scope"
        # cgroup.freeze=1 alone (before kernel settles frozen 1) is NOT fully frozen.
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: "1" if p.endswith("cgroup.freeze") else "populated 1\nfrozen 0"):
            self.assertFalse(tm.scope_fully_frozen(cg))
        with patch.object(tm, "read_trim", side_effect=lambda p, *a: "1" if p.endswith("cgroup.freeze") else "populated 1\nfrozen 1"):
            self.assertTrue(tm.scope_fully_frozen(cg))
        # Confirmation snapshot in cmd_veil_sync recomputes shell_pids and frozen_window_addrs:
        # if the target thawed during the batch, placed must NOT include it.
        raw_before = [
            {"address": "0xa", "pid": 100, "initialTitle": "app", "at": [10, 20], "size": [300, 400],
             "workspace": {"id": 1}, "floating": False, "pinned": False, "mapped": True, "hidden": False,
             "focusHistoryID": 1, "fullscreen": 0},
            {"address": "0x1a", "pid": SHELL, "initialTitle": "tm-veil:0xa", "at": [0, 0], "size": [10, 10],
             "workspace": {"id": 1}, "floating": True, "pinned": False, "mapped": True, "hidden": False,
             "focusHistoryID": 2, "fullscreen": 0},
        ]
        raw_after = [
            raw_before[0],
            dict(raw_before[1], at=[10, 20], size=[300, 400]),
        ]
        calls = {"clients": 0}

        def hypr_q(q):
            if q == "clients":
                calls["clients"] += 1
                return raw_before if calls["clients"] == 1 else raw_after
            return [{"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}}]

        frozen_seq = iter([{"0xa"}, set()])
        rt = unittest.mock.Mock()
        outs = []
        with patch.object(tm, "hypr_query", side_effect=hypr_q), \
                patch.object(tm, "shell_pids", return_value={SHELL}), \
                patch.object(tm, "frozen_window_addrs", side_effect=lambda *a: next(frozen_seq)), \
                patch.object(tm, "read_json", return_value=None), \
                patch.object(tm, "runtime", return_value=rt), \
                patch.object(tm, "hypr_batch", return_value=True), \
                patch.object(tm, "out", side_effect=outs.append):
            tm.cmd_veil_sync(False)
        self.assertEqual(outs[0]["placed"], [])
        self.assertEqual(outs[0]["placed_veils"], {})
        # PID veil reveal requires actual T/t state (not running S with pending SIGSTOP).
        stat_s = "9 (app) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"
        stat_t = "9 (app) T 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"
        self.assertFalse(tm.pid_fully_stopped_stat(stat_s, 777))
        self.assertTrue(tm.pid_fully_stopped_stat(stat_t, 777))
        self.assertFalse(tm.pid_fully_stopped_stat(stat_t, 778))
        # Restack-only batch (veil already at exact target geometry) STILL confirms post-batch:
        # if target resumed during the restack batch, placed must be empty.
        restack_raw = [
            {"address": "0xa", "pid": 100, "initialTitle": "app", "at": [10, 20], "size": [300, 400],
             "workspace": {"id": 1}, "floating": True, "pinned": False, "mapped": True, "hidden": False,
             "focusHistoryID": 1, "fullscreen": 0},
            {"address": "0x1a", "pid": SHELL, "initialTitle": "tm-veil:0xa", "at": [10, 20], "size": [300, 400],
             "workspace": {"id": 1}, "floating": True, "pinned": False, "mapped": True, "hidden": False,
             "focusHistoryID": 2, "fullscreen": 0},
        ]
        prev_same_geo = {"geo": {"0xa": geo("0x1a", 1, [10, 20, 300, 400])}, "zsig": {}}
        r_calls = {"clients": 0}

        def r_hypr_q(q):
            if q == "clients":
                r_calls["clients"] += 1
                return restack_raw
            return [{"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}}]

        r_frozen = iter([{"0xa"}, set()])
        r_outs = []
        with patch.object(tm, "hypr_query", side_effect=r_hypr_q), \
                patch.object(tm, "shell_pids", return_value={SHELL}), \
                patch.object(tm, "frozen_window_addrs", side_effect=lambda *a: next(r_frozen)), \
                patch.object(tm, "read_json", return_value=tm.veil_state_to_json(prev_same_geo)), \
                patch.object(tm, "runtime", return_value=rt), \
                patch.object(tm, "hypr_batch", return_value=True), \
                patch.object(tm, "out", side_effect=r_outs.append):
            tm.cmd_veil_sync(True)
        self.assertEqual(r_calls["clients"], 2)
        self.assertGreater(r_outs[0]["commands"], 0)
        self.assertEqual(r_outs[0]["placed"], [])
        self.assertEqual(r_outs[0]["placed_veils"], {})

    def test_governor_profile_tuning_and_anr_mode_tolerance_restore(self):
        # Governor profile tuning parity with Rust
        base16 = tm.MemProfile.for_total_mb(16384)
        auto_low = base16.tuned("auto", 1, 4096)
        self.assertGreater(auto_low.elevated_enter, base16.elevated_enter)
        self.assertLess(auto_low.idle_elevated_s, base16.idle_elevated_s)
        self.assertEqual(base16.tuned("auto", 100, 4096).elevated_enter, base16.elevated_enter)
        base32 = tm.MemProfile.for_total_mb(32768)
        self.assertEqual(base32.tuned("auto", 1, 4096).elevated_enter, base32.elevated_enter)
        pro = base16.tuned("proactive", 1, 4096)
        con = base16.tuned("conservative", 1, 4096)
        self.assertGreater(pro.elevated_enter, auto_low.elevated_enter)
        self.assertGreater(pro.budget_elevated_mb, base16.budget_elevated_mb)
        self.assertLess(con.elevated_enter, base16.elevated_enter)
        self.assertLess(con.budget_elevated_mb, base16.budget_elevated_mb)
        # New prefs validation
        for k, good, bad in (
            ("governorProfile", ("auto", "proactive", "conservative", "off"), ("turbo", "")),
            ("anrMode", ("auto", "freeze", "off"), ("never", "1")),
            ("monitorSurface", ("glass", "solid", "clear"), ("neon", "")),
        ):
            kind = tm.PREF_KEYS[k]
            for v in good:
                self.assertEqual(tm.pref_value(kind, v), v)
            for v in bad:
                self.assertIsNone(tm.pref_value(kind, v))
        # ANR mode tolerance & exact restore of both dialog and pings
        self.assertEqual(tm.anr_idle_pings("auto", 16384), tm.IDLE_TOLERANT_PINGS)
        self.assertIsNone(tm.anr_idle_pings("auto", 32768))
        self.assertIsNone(tm.anr_idle_pings("freeze", 16384))
        self.assertTrue(tm.anr_want_suppress("off", False))
        self.assertFalse(tm.anr_want_suppress("auto", False))
        fake = FakeAnr(dialog=True, pings=3)
        g = tm.AnrGuard(fake)
        self.assertTrue(g.tolerate_if(6, lambda: True))
        self.assertEqual((fake.dialog, fake.pings), (True, 6))
        self.assertEqual(fake.file["pings"], 3)
        self.assertTrue(g.suppress())
        self.assertEqual(fake.dialog, False)
        self.assertEqual(fake.file["pings"], 3)
        self.assertFalse(g.tolerate_if(6, lambda: False))
        self.assertEqual(fake.dialog, False)
        self.assertTrue(g.tolerate_if(6, lambda: True))
        self.assertEqual((fake.dialog, fake.pings), (True, 6))
        # Racing reload / no-op eval during restore keeps anr.json (pings=3) intact.
        fake.eval_noop = True
        self.assertFalse(g.restore_if(lambda: True))
        self.assertEqual(fake.pings, 6)
        self.assertEqual(fake.file["pings"], 3)
        fake.eval_noop = False
        self.assertTrue(g.restore_if(lambda: True))
        self.assertEqual((fake.dialog, fake.pings), (True, 3))
        self.assertIsNone(fake.file)
        # Browser prewarm service is classified as Helper (never hammered while focused);
        # focused services are skipped in Elevated, unfocused services are idle-capped,
        # and Elevated cuts off reclaim at 3.0 PSI to prevent refault churn.
        self.assertEqual(
            tm.gov_classify("/u/app.slice/omarchy-browser-prewarm.service", ["chrome"], False, False, True),
            "helper",
        )
        self.assertEqual(tm.gov_policy("service", "elevated", True, base16), (False, None))
        sq, rp = tm.gov_policy("service", "elevated", False, base16)
        self.assertFalse(sq)
        self.assertTrue(rp["per_idle_cap"] and rp["min_idle_s"] > 0)
        self.assertEqual(tm.gov_reclaim_chunk(2048 * tm.MIB, 4.0, 1024 * tm.MIB, "elevated", False, base16), 0)
        self.assertGreater(tm.gov_reclaim_chunk(2048 * tm.MIB, 4.0, 1024 * tm.MIB, "critical", False, base16), 0)


class FakeCgroups:
    """An in-memory cgroup v2 tree, {cgroup: {file: content}}. Switching the
    cpu controller on in a cgroup gives its children their cpu.* files, as
    the kernel does; a clamp reads back quantized."""
    CPU = {"cpu.weight": "100", "cpu.uclamp.max": "max", "cpu.max": "max 100000"}

    def __init__(self, tree):
        self.t = tree
        self.writes = []
        self.deny = set()

    def read_trim(self, path, cap=None):
        if not path.startswith(tm.CGROOT + "/"):
            return None
        rel, _, name = path[len(tm.CGROOT):].rpartition("/")
        return self.t.get(rel, {}).get(name)

    def children(self, rel):
        if rel not in self.t:
            return None
        pre = rel + "/"
        return [k[len(pre):] for k in self.t if k.startswith(pre) and "/" not in k[len(pre):]]

    def write(self, rel, name, value):
        self.writes.append((rel, name, value))
        if not tm.cg_path_ok(rel) or rel not in self.t or (rel, name) in self.deny:
            return False
        f = self.t[rel]
        if name == "cgroup.subtree_control":
            ctl = set(f.get(name, "").split())
            if value == "+cpu":
                if "cpu" not in f.get("cgroup.controllers", "").split():
                    return False
                ctl.add("cpu")
                for c in self.children(rel):
                    self.t[rel + "/" + c].update(self.CPU)
            elif value == "-cpu":
                ctl.discard("cpu")
                for c in self.children(rel):
                    for k in self.CPU:
                        self.t[rel + "/" + c].pop(k, None)
            else:
                return False
            f[name] = " ".join(sorted(ctl))
            return True
        if name not in f:
            return False
        f[name] = "46.09" if (name, value) == ("cpu.uclamp.max", "46.00") else value
        return True


class GovernorQos(unittest.TestCase):
    """cpu.weight plans against a cgroup tree shaped like Omarchy's: Chrome
    directly under app.slice, launcher apps inside app-graphical.slice, where
    the cpu controller is off until someone asks for it."""

    def setUp(self):
        app = tm.user_root() + "/app.slice"
        self.gfx = app + "/app-graphical.slice"
        self.chrome = app + "/chrome.scope"
        self.editor, self.idle, self.term = (self.gfx + "/" + n for n in ("editor.scope", "idle.scope", "ghostty.scope"))
        self.fake = FakeCgroups({
            app: {"cgroup.controllers": "cpu memory pids", "cgroup.subtree_control": "cpu memory pids"},
            self.chrome: dict(FakeCgroups.CPU),
            self.gfx: dict(FakeCgroups.CPU, **{"cgroup.controllers": "cpu memory pids",
                                               "cgroup.subtree_control": "memory pids"}),
            self.editor: {}, self.idle: {}, self.term: {},
        })
        self.plan = {self.gfx: (300, None), self.editor: (300, None),
                     self.idle: (20, 46), self.chrome: (20, 46)}
        tm.gov_write_state({})
        for name, fn in (("read_trim", self.fake.read_trim), ("cg_write", self.fake.write),
                         ("cg_children", self.fake.children)):
            p = patch.object(tm, name, side_effect=fn)
            p.start()
            self.addCleanup(p.stop)
        p = patch.object(tm.sys, "stderr")
        p.start()
        self.addCleanup(p.stop)
        with patch.object(tm.MemProfile, "current", return_value=tm.MemProfile.for_total_mb(16 * 1024)):
            self.gov = tm.Governor()

    def cpu(self, cg):
        f = self.fake.t[cg]
        return f.get("cpu.weight"), f.get("cpu.uclamp.max")

    def controller_on(self):
        return "cpu" in self.fake.t[self.gfx]["cgroup.subtree_control"].split()

    def test_plan_is_applied_where_weights_count_and_fully_undone(self):
        g = self.gov
        applied = g._apply_qos_plan(self.plan)
        self.assertEqual(applied, {self.gfx: (300, None), self.editor: (300, None),
                                   self.idle: (20, 46), self.chrome: (20, 46)})
        # The slice's cpu controller was switched on so its apps can be
        # weighted; the boost carries no clamp, the demotions do.
        self.assertTrue(self.controller_on())
        self.assertEqual(g.saved_ctrl, {self.gfx})
        self.assertEqual(self.cpu(self.gfx), ("300", "max"))
        self.assertEqual(self.cpu(self.editor), ("300", "max"))
        self.assertEqual(self.cpu(self.idle), ("20", "46.09"))
        self.assertEqual(self.cpu(self.chrome), ("20", "46.09"))
        self.assertEqual(self.cpu(self.term), ("100", "max"))
        # Ownership is on disk for the next start to undo.
        st = tm.gov_state()
        self.assertEqual(st["saved_ctrl"], [self.gfx])
        self.assertEqual(st["saved_cpu"][self.chrome], {"orig": "100", "wrote": 20})
        self.assertEqual(st["saved_uclamp"][self.idle], {"orig": "max", "wrote": "46.09"})
        # The same plan again writes nothing.
        n = len(self.fake.writes)
        self.assertEqual(g._apply_qos_plan(self.plan), applied)
        self.assertEqual(len(self.fake.writes), n)
        # Nothing targeted any more: weights and clamps go back at once...
        self.assertEqual(g._apply_qos_plan({}), {})
        for cg in (self.gfx, self.editor, self.idle, self.chrome, self.term):
            self.assertEqual(self.cpu(cg), ("100", "max"), cg)
        self.assertEqual((g.saved_cpu, g.saved_uclamp), ({}, {}))
        # ...and the controller after QOS_IDLE_TICKS quiet ticks.
        for _ in range(tm.QOS_IDLE_TICKS - 2):
            g._apply_qos_plan({})
        self.assertTrue(self.controller_on())
        g._apply_qos_plan({})
        self.assertFalse(self.controller_on())
        self.assertEqual(self.cpu(self.editor), (None, None))
        self.assertEqual(g.saved_ctrl, set())
        self.assertEqual(tm.gov_state()["saved_ctrl"], [])

    def test_a_demotion_that_ends_drops_only_its_clamp(self):
        g = self.gov
        g._apply_qos_plan({self.chrome: (20, 46)})
        self.assertEqual(self.cpu(self.chrome), ("20", "46.09"))
        # Memory pressure is over but the CPUs are still contended: the
        # weight stays, the clamp goes.
        self.assertEqual(g._apply_qos_plan({self.chrome: (20, None)}), {self.chrome: (20, None)})
        self.assertEqual(self.cpu(self.chrome), ("20", "max"))
        self.assertEqual(g.saved_uclamp, {})
        # Chrome gets the focus: boosted, the original weight still on record.
        self.assertEqual(g._apply_qos_plan({self.chrome: (300, None)}), {self.chrome: (300, None)})
        self.assertEqual(self.cpu(self.chrome), ("300", "max"))
        self.assertEqual(g.saved_cpu[self.chrome], ("100", 300))

    def test_settings_of_others_are_left_alone(self):
        g, f = self.gov, self.fake.t
        # A weight the user or systemd set is never replaced.
        f[self.chrome]["cpu.weight"] = "50"
        self.assertEqual(g._apply_qos_plan({self.chrome: (20, None)}), {})
        self.assertEqual((self.cpu(self.chrome)[0], g.saved_cpu), ("50", {}))
        # One of ours that changed since is theirs now: not restored.
        f[self.chrome]["cpu.weight"] = "100"
        g._apply_qos_plan({self.chrome: (20, None)})
        f[self.chrome]["cpu.weight"] = "70"
        g._apply_qos_plan({})
        self.assertEqual((self.cpu(self.chrome)[0], g.saved_cpu), ("70", {}))
        # A controller that cannot be switched on is not retried, and
        # nothing is recorded as ours.
        self.fake.deny.add((self.gfx, "cgroup.subtree_control"))
        self.assertEqual(g._apply_qos_plan({self.editor: (300, None)}), {})
        self.assertEqual((g.saved_ctrl, g.ctrl_failed), (set(), {self.gfx}))
        n = len(self.fake.writes)
        g._apply_qos_plan({self.editor: (300, None)})
        self.assertEqual(len(self.fake.writes), n)
        # Nor one the slice does not have.
        g.ctrl_failed.clear()
        self.fake.deny.clear()
        f[self.gfx]["cgroup.controllers"] = "memory pids"
        self.assertEqual(g._apply_qos_plan({self.editor: (300, None)}), {})
        self.assertFalse(self.controller_on())
        # Outside app.slice the controller is never ours to switch on: a
        # cgroup that cannot be weighted there is skipped.
        bg = tm.user_root() + "/background.slice"
        f[bg] = {"cgroup.controllers": "cpu memory pids", "cgroup.subtree_control": "memory pids"}
        f[bg + "/x.scope"] = {}
        n = len(self.fake.writes)
        self.assertEqual(g._apply_qos_plan({bg + "/x.scope": (25, None)}), {})
        self.assertEqual(len(self.fake.writes), n)
        self.assertEqual(g.saved_ctrl, set())

    def test_release_restores_everything_after_a_crash(self):
        self.gov._apply_qos_plan(self.plan)
        # The daemon dies here; the next start (and `governor-release`)
        # work from governor.json alone: 4 weights, 2 clamps, 1 controller.
        self.assertEqual(tm.governor_release(), 7)
        for cg in (self.gfx, self.chrome):
            self.assertEqual(self.cpu(cg), ("100", "max"), cg)
        self.assertFalse(self.controller_on())
        st = tm.gov_state()
        self.assertEqual((st["saved_cpu"], st["saved_uclamp"], st["saved_ctrl"]), ({}, {}, []))
        self.assertEqual(tm.governor_release(), 0)
        # A controller whose children now carry someone else's CPU setting
        # stays on: switching it off would drop that setting.
        tm.Governor()._apply_qos_plan(self.plan)
        self.fake.t[self.term]["cpu.weight"] = "500"
        self.assertEqual(tm.governor_release(), 6)
        self.assertTrue(self.controller_on())
        self.assertEqual(self.cpu(self.term), ("500", "max"))
        self.assertEqual(self.cpu(self.editor), ("100", "max"))

    def test_status_carries_the_new_signals_and_drops_the_old_ones(self):
        g = self.gov
        g.fc_guard, g.cpu_busy, g.refault_rate, g.reclaimed = True, True, 5.26, 300 * M
        g.write_status([], [("a.scope", "chrome", 20, 46)])
        st = tm.governor_status()
        self.assertEqual((st["filecache_guard"], st["cpu_busy"], st["refault_mb_s"], st["reclaimed_mb"]),
                         (True, True, 5.3, 300))
        self.assertEqual(st["napped"], [{"unit": "a.scope", "name": "chrome", "weight": 20, "uclamp": 46}])
        self.assertFalse({"fg_low_mb", "fg_unit"} & set(st))
        # Hostile or stale values never reach the UI.
        tm.gov_write_state({"level": "calm", "refault_mb_s": float("inf"), "cpu_busy": "yes",
                            "filecache_guard": 1})
        st = tm.governor_status()
        self.assertEqual((st["refault_mb_s"], st["cpu_busy"], st["filecache_guard"]), (0.0, False, False))
        # memory.low written by the removed focused-app protection is still
        # put back once, on upgrade.
        cg = tm.user_root() + "/app.slice"
        self.fake.t[cg]["memory.low"] = str(256 * M)
        tm.gov_write_state({"saved_low": {cg: {"orig": "0", "wrote": 256 * M}}})
        self.assertEqual(tm.governor_release(), 1)
        self.assertEqual(self.fake.t[cg]["memory.low"], "0")
        self.assertNotIn("saved_low", tm.gov_state())

    def test_session_uclamp_cleanup_only_touches_owned_thread_identities(self):
        # Thread 101 (start 5000): owned (0 -> 573) -> must be restored to 0.
        # Thread 102 (start 6000): pre-existing 573, NOT owned -> must NEVER be touched.
        # Thread 103 (start 7000): owned with start 7000, but TID recycled (start 9999) -> skip.
        # Thread 104 (start 8000): owned, restore fails -> retained in rem for retry.
        saved = {
            "100:101:5000": (0, 573),
            "100:103:7000": (0, 573),
            "100:104:8000": (0, 573),
        }
        uclamps = {101: 573, 102: 573, 103: 573, 104: 573}
        starts = {(100, 101): 5000, (100, 102): 6000, (100, 103): 9999, (100, 104): 8000}

        def set_fn(tid, val):
            if tid == 104:
                return False
            uclamps[tid] = val
            return True

        restored, rem = tm._release_session_tids_with(
            saved,
            lambda p, t: starts.get((p, t)),
            lambda t: uclamps.get(t),
            set_fn,
        )
        self.assertEqual(restored, 1)
        self.assertEqual(uclamps[101], 0)
        self.assertEqual(uclamps[102], 573)
        self.assertEqual(uclamps[103], 573)
        self.assertEqual(uclamps[104], 573)
        self.assertEqual(rem, {"100:104:8000": (0, 573)})

        # Round-trip serialization through governor.json format.
        loaded = tm._load_saved_session_tids({
            "saved_session_uclamp_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in rem.items()}
        })
        self.assertEqual(loaded, rem)

        # End-to-end apply + release via Governor: pre-existing thread 202 (573) is never claimed or reset,
        # and failing threads (203: e.g. pipewire uclamp_max=128 or fusermount3 EPERM) are cached and never retried.
        g = self.gov
        live_uc = {201: 0, 202: 573, 203: 0}
        live_st = {(200, 201): 1111, (200, 202): 2222, (200, 203): 3333}
        attempts = []

        def apply_set(tid, val):
            attempts.append((tid, val))
            if tid == 203:
                return False
            live_uc[tid] = val
            return True

        with patch.object(tm, "_session_slice_threads",
                          return_value=[(200, 201, 1111), (200, 202, 2222), (200, 203, 3333)]), \
                patch.object(tm, "_thread_start_time", side_effect=lambda p, t: live_st.get((p, t))), \
                patch.object(tm, "_get_task_uclamp_min", side_effect=lambda t: live_uc.get(t)), \
                patch.object(tm, "_set_task_uclamp_min", side_effect=apply_set):
            g._apply_session_task_uclamp(573)
            self.assertEqual(live_uc, {201: 573, 202: 573, 203: 0})
            self.assertEqual(g.saved_session_tids, {"200:201:1111": (0, 573)})
            self.assertEqual(g.session_tid_failed, {"200:203:3333"})
            self.assertEqual(tm.gov_state().get("saved_session_uclamp_tids"),
                             {"200:201:1111": {"orig": 0, "wrote": 573}})
            # Second tick must do zero writes / zero retries on thread 203.
            attempts.clear()
            with patch.object(g, "persist") as mock_persist:
                g._apply_session_task_uclamp(573)
                self.assertEqual(attempts, [])
                mock_persist.assert_not_called()
            g._apply_session_task_uclamp(None)
            self.assertEqual(live_uc, {201: 0, 202: 573, 203: 0})
            self.assertEqual(g.saved_session_tids, {})
            self.assertEqual(g.session_tid_failed, set())


if __name__ == "__main__":
    unittest.main()
