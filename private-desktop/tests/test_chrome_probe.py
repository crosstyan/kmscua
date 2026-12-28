"""Offline unit tests for `private-desktop/chrome_probe.py` (extracted from inline tests)."""
from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

PD_DIR = Path(__file__).resolve().parent.parent
if str(PD_DIR) not in sys.path:
    sys.path.insert(0, str(PD_DIR))

import chrome_probe as cp


class ChromeProbeUnitTests(unittest.TestCase):
    def test_argv_excludes_remote_debugging_port_no_sandbox_and_password_store(self) -> None:
        for ozone in ("wayland", "x11"):
            argv = cp.build_chrome_argv("/usr/bin/google-chrome-stable", "/tmp/probe-prof", ozone)
            self.assertIn("--remote-debugging-pipe", argv)
            self.assertIn("--user-data-dir=/tmp/probe-prof", argv)
            self.assertIn(f"--ozone-platform={ozone}", argv)
            self.assertIn("--disable-features=WebAssemblyTrapHandler", argv)
            for arg in argv:
                self.assertFalse(arg.startswith("--remote-debugging-port"), arg)
                self.assertFalse(arg.startswith("--password-store"), arg)
                self.assertNotEqual(arg, "--no-sandbox")
        with self.assertRaises(cp.ProbeError):
            cp.build_chrome_argv("/usr/bin/chrome", "relative/profile", "wayland")

    def test_browser_discovery_missing_and_invalid_env(self) -> None:
        self.assertIsNone(cp.find_browser(env={"PATH": "/nonexistent-kmscua-bin"}))
        with self.assertRaises(cp.ProbeError):
            cp.find_browser(env={"KMSCUA_TEST_CHROME": "relative-chrome"})
        with self.assertRaises(cp.ProbeError):
            cp.find_browser(explicit="/nonexistent-kmscua-chrome")
        with tempfile.TemporaryDirectory() as td:
            stub = Path(td) / "google-chrome-stable"
            stub.write_text("#!/bin/sh\nexit 0\n")
            stub.chmod(0o755)
            self.assertEqual(cp.find_browser(env={"PATH": td}), str(stub))
            with self.assertRaises(cp.ProbeError):
                cp.find_browser(env={"PATH": td, "KMSCUA_TEST_CHROME": "/nonexistent-override-chrome"})

    def test_split_coalesced_replies_and_events_and_session_match(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cdp = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0)
        try:
            cdp.session_id = "sess-A"
            payload = (
                b'{"method":"Page.loadEventFired","params":{}}\0'
                b'{"id":1,"sessionId":"sess-OTHER","result":{"wrong":true}}\0'
                b'{"id":1,"sessionId":"sess-A","result":{"ok":1}}\0'
                b'{"id":2,"sessionId":"sess-A","result":{"ok":2}}\0'
            )
            os.write(s2c_w, payload[:25])
            t = threading.Thread(target=lambda: (time.sleep(0.03), os.write(s2c_w, payload[25:])), daemon=True)
            t.start()
            self.assertEqual(cdp.call("Test.one"), {"ok": 1})
            self.assertEqual(cdp.call("Test.two"), {"ok": 2})
            t.join(timeout=1.0)
            sent = os.read(c2s_r, 4096).split(b"\0")
            self.assertEqual(json.loads(sent[0])["sessionId"], "sess-A")
            self.assertEqual(json.loads(sent[1])["id"], 2)
        finally:
            cdp.close()
            os.close(c2s_r)
            os.close(s2c_w)

    def test_oversized_frame_and_hung_write_rejected(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cdp = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0, max_frame_bytes=64)
        try:
            os.write(s2c_w, b"x" * 100)
            with self.assertRaisesRegex(cp.ProbeError, "byte limit"):
                cdp.call("Test.oversize")
        finally:
            cdp.close()
            os.close(c2s_r)
            os.close(s2c_w)

        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cp._set_nonblocking(c2s_w)
        while True:
            try:
                os.write(c2s_w, b"A" * 4096)
            except BlockingIOError:
                break
        cdp2 = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 0.15)
        try:
            with self.assertRaisesRegex(cp.ProbeError, "timed out"):
                cdp2.call("Test.hungWrite")
        finally:
            cdp2.close()
            os.close(c2s_r)
            os.close(s2c_w)

    def test_failed_spawn_reports_stderr(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fake = Path(td) / "fake-chrome"
            fake.write_text("#!/bin/sh\necho 'No usable sandbox! Update your kernel' >&2\nexit 1\n")
            fake.chmod(0o755)
            cdp = cp.CdpPipe.launch([str(fake)], dict(os.environ), deadline=time.monotonic() + 5.0)
            try:
                with self.assertRaisesRegex(cp.ProbeError, "No usable sandbox"):
                    cdp.call("Browser.getVersion", browser_level=True)
            finally:
                cdp.close()

    def test_cua_mcp_partial_line_and_undrained_stderr_times_out_and_cleans_up(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            pid_file = Path(td) / "mcp.pid"
            fake_cua = Path(td) / "fake-cua"
            fake_cua.write_text(
                f"#!{sys.executable}\nimport os, sys, time\n"
                f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "sys.stderr.write('E' * 262144); sys.stderr.flush()\n"
                "sys.stdout.write('{\"jsonrpc\":\"2.0\"'); sys.stdout.flush()\n"
                "time.sleep(30)\n"
            )
            fake_cua.chmod(0o755)
            t0 = time.monotonic()
            with self.assertRaisesRegex(cp.ProbeError, "timed out"):
                cp.CuaMcpClient(str(fake_cua), Path(td), deadline=t0 + 0.25)
            self.assertLess(time.monotonic() - t0, 3.0)
            self.assertFalse(Path(f"/proc/{int(pid_file.read_text().strip())}").exists())

    def test_leader_exits_ahead_of_term_resistant_child_and_profile_retention(self) -> None:
        cp._ensure_default_sigchld()
        with tempfile.TemporaryDirectory() as td:
            prof = Path(td) / "profile"
            prof.mkdir()
            (prof / "Cookies").write_text("in-use")
            child_pid_file = Path(td) / "child.pid"
            script = (
                "import os, signal, time\n"
                "if os.fork() > 0: os._exit(0)\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"open({str(child_pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "time.sleep(30)\n"
            )
            proc = subprocess.Popen([sys.executable, "-c", script], start_new_session=True)
            try:
                until = time.monotonic() + 3.0
                while not child_pid_file.is_file() or not child_pid_file.read_text().strip():
                    self.assertLess(time.monotonic(), until)
                    time.sleep(0.01)
                child_pid = int(child_pid_file.read_text().strip())
                while cp._waitid_no_reap(proc.pid)[0] != "zombie":
                    self.assertLess(time.monotonic(), until)
                    time.sleep(0.01)
                self.assertFalse(cp.cleanup_profile_dir(prof, clean=False))
                self.assertTrue((prof / "Cookies").is_file())
                clean = cp.terminate_pinned_group(proc, grace_s=0.1, kill_wait_s=1.0)
                self.assertTrue(clean)
                self.assertFalse(Path(f"/proc/{child_pid}").exists())
                self.assertTrue(cp.cleanup_profile_dir(prof, clean=clean))
                self.assertFalse(prof.exists())
            finally:
                if proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=1.0)

    def test_large_stderr_tail_uses_bounded_pread_without_mutating_offset(self) -> None:
        with tempfile.TemporaryFile() as tf:
            os.write(tf.fileno(), b"X" * (1 << 20) + b"\nTAIL_SENTINEL_98765\n")
            pos_before = os.lseek(tf.fileno(), 0, os.SEEK_CUR)
            lengths: list[int] = []
            orig = os.pread
            with mock.patch("os.pread", side_effect=lambda fd, n, off: (lengths.append(n), orig(fd, n, off))[1]):
                tail = cp._read_file_tail(tf, max_chars=2000, max_bytes=8192)
            self.assertEqual(pos_before, os.lseek(tf.fileno(), 0, os.SEEK_CUR))
            self.assertEqual(lengths, [8192])
            self.assertIn("TAIL_SENTINEL_98765", tail)

    def test_failed_post_spawn_setup_retains_profile_if_uncertain(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            prof = Path(td) / "live-prof"
            prof.mkdir()
            (prof / "SingletonLock").write_text("active")
            fake_chrome = Path(td) / "fake-chrome"
            fake_chrome.write_text("#!/bin/sh\nsleep 30\n")
            fake_chrome.chmod(0o755)
            spawned: list[subprocess.Popen] = []
            orig_popen = subprocess.Popen
            with (
                mock.patch("tempfile.mkdtemp", return_value=str(prof)),
                mock.patch.object(cp, "_set_nonblocking", side_effect=OSError("nb boom")),
                mock.patch.object(cp, "terminate_pinned_group", return_value=False) as mock_term,
                mock.patch("subprocess.Popen", side_effect=lambda *a, **k: (spawned.append(p := orig_popen(*a, **k)), p)[1]),
            ):
                with self.assertRaisesRegex(OSError, "nb boom"):
                    cp.run_probe(Path(td), browser_path=str(fake_chrome), control_path=Path(__file__))
            self.assertEqual(mock_term.call_count, 1)
            self.assertTrue((prof / "SingletonLock").is_file())
            for p in spawned:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                p.wait(timeout=1.0)

    def test_raf_focus_and_click_verifiers(self) -> None:
        with self.assertRaisesRegex(cp.ProbeError, "animation frame"):
            cp.verify_raf_result({"ok": False, "frames": 0, "reason": "fewer than two"})
        with self.assertRaisesRegex(cp.ProbeError, "wrong focus"):
            cp.verify_focus_matches(lambda: {"id": 9, "title": "Other"}, "kmscua-probe", time.monotonic() + 0.05)
        with self.assertRaisesRegex(cp.ProbeError, "trusted DOM click"):
            cp.verify_click_state({"clicks": 1, "trustedClicks": 0}, {"isTrusted": False})
        ok = cp.verify_click_state({"clicks": 1, "trustedClicks": 1}, {"isTrusted": True})
        self.assertTrue(ok["isTrusted"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
