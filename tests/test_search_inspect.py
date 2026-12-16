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


if __name__ == '__main__':
    unittest.main()
