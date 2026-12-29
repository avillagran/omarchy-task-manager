import json
import os
import pathlib
import subprocess
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
LIGHT = str(ROOT / 'bin' / 'task-manager-light.sh')
RUST_REL = ROOT / 'bin' / 'task-manager-rs' / 'target' / 'release' / 'task-manager'
RUST_DBG = ROOT / 'bin' / 'task-manager-rs' / 'target' / 'debug' / 'task-manager'


def _rust_bin():
    if RUST_REL.is_file():
        return str(RUST_REL)
    if RUST_DBG.is_file():
        return str(RUST_DBG)
    return None


class SearchAndInspectTest(unittest.TestCase):
    def test_search_finds_small_process_by_cmdline_and_pid(self):
        # Spawn a tiny (<5 MiB) sleep process with a unique cmdline token
        token = f'tm_probe_token_{os.getpid()}'
        proc = subprocess.Popen(
            [sys.executable, '-c', f'import time; _="{token}"; time.sleep(30)'],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            py_res = json.loads(subprocess.check_output([LIGHT, 'search', token]).decode())
            self.assertEqual(set(py_res.keys()), {'background', 'system'})
            self.assertTrue(
                any(r['pid'] == proc.pid or token in r.get('cmdline', '') for r in py_res['background']),
                f'Python search missed tiny process: {py_res}',
            )
            rb = _rust_bin()
            if rb:
                rs_res = json.loads(subprocess.check_output([rb, 'search', token]).decode())
                self.assertEqual(set(rs_res.keys()), {'background', 'system'})
                self.assertTrue(
                    any(r['pid'] == proc.pid or token in r.get('cmdline', '') for r in rs_res['background']),
                    f'Rust search missed tiny process: {rs_res}',
                )
                self.assertEqual(
                    set(py_res['background'][0].keys()),
                    set(rs_res['background'][0].keys()),
                )
        finally:
            proc.terminate()
            proc.wait(timeout=5)

    def test_search_empty_query_is_safe(self):
        res = json.loads(subprocess.check_output([LIGHT, 'search', '   ']).decode())
        self.assertEqual(res, {'background': [], 'system': []})

    def test_inspect_self_parity_and_missing_pid(self):
        pid = str(os.getpid())
        py_res = json.loads(subprocess.check_output([LIGHT, 'inspect', pid]).decode())
        self.assertTrue(py_res['ok'])
        self.assertEqual(py_res['pid'], os.getpid())
        self.assertGreater(py_res['rss_kb'], 0)
        self.assertGreater(py_res['pss_kb'], 0)
        self.assertGreaterEqual(py_res['threads'], 1)
        self.assertTrue(len(py_res['members']) >= 1)

        gone = json.loads(subprocess.check_output([LIGHT, 'inspect', '999999999']).decode())
        self.assertEqual(gone, {'ok': False})

        rb = _rust_bin()
        if rb:
            rs_res = json.loads(subprocess.check_output([rb, 'inspect', pid]).decode())
            self.assertTrue(rs_res['ok'])
            self.assertEqual(set(py_res.keys()), set(rs_res.keys()))
            self.assertEqual(set(py_res['members'][0].keys()), set(rs_res['members'][0].keys()))
            rs_gone = json.loads(subprocess.check_output([rb, 'inspect', '999999999']).decode())
            self.assertEqual(rs_gone, {'ok': False})

    def test_multi_term_plus_search_and_inspect_by_name(self):
        tok_a = f'tm_alpha_{os.getpid()}'
        tok_b = f'tm_beta_{os.getpid()}'
        pa = subprocess.Popen(
            [sys.executable, '-c', f'import time; _="{tok_a}"; time.sleep(30)'],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        pb = subprocess.Popen(
            [sys.executable, '-c', f'import time; _="{tok_b}"; time.sleep(30)'],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            q = f'{tok_a} + {tok_b}'
            bins = [LIGHT] + ([_rust_bin()] if _rust_bin() else [])
            for b in bins:
                res = json.loads(subprocess.check_output([b, 'search', q]).decode())
                # Both distinct processes (or grouped python3 with >=2 procs) must be found
                total_procs = sum(r.get('procs', 0) for r in res['background'])
                self.assertGreaterEqual(total_procs, 2, f'multi-term search failed on {b}: {res}')

                # inspect --name finds live tok_a
                ins = json.loads(subprocess.check_output([b, 'inspect', '--name', tok_a]).decode())
                self.assertTrue(ins['ok'], f'inspect --name missed live process on {b}: {ins}')
                self.assertIn(pa.pid, [m['pid'] for m in ins['members']])

                # inspect --name returns waiting=true for absent process
                miss = json.loads(subprocess.check_output([b, 'inspect', '--name', 'tm_no_such_proc_xyz987']).decode())
                self.assertEqual(miss, {'ok': False, 'waiting': True, 'query': 'tm_no_such_proc_xyz987'})
        finally:
            for p in (pa, pb):
                p.terminate()
                p.wait(timeout=5)


if __name__ == '__main__':
    unittest.main()
