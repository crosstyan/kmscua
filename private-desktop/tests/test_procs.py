"""Offline unit tests for `pdlib.procs`: ManagedGroup, Linux 5.15 Tegra zombie fix, pidfd sweep, RegisteredRuns."""
from __future__ import annotations

import errno
import os
import select
import shutil
import signal
import socket
import struct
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

from pdlib.procs import (
    ManagedGroup,
    ProcInspectError,
    RegisteredRuns,
    SysEnv,
    _classify_zombie_thread_group,
    match_session_orphan,
    parse_stat,
    scan_session_orphans,
    stop_managed_groups,
    stream_environ_has_markers,
    sweep_session_orphans,
)
from pdlib.server import recv_until_eof_or_limit, sendall_bounded


def _fake_stat(pid: int, state: str = "S", pgrp: int = 100, sid: int = 100, start: int = 12345) -> bytes:
    # Fields after '(comm)': state ppid pgrp session tty_nr tpgid flags minflt cminflt majflt cmajflt utime stime cutime cstime priority nice num_threads itrealvalue starttime
    rest = [state, "1", str(pgrp), str(sid)] + ["0"] * 15 + [str(start)]
    return f"{pid} (proc name) {' '.join(rest)}\n".encode()


class ProcsTests(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory(prefix="pd-procs-")
        self.tmp = Path(self._td.name)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_parse_stat_with_parens_in_comm(self) -> None:
        raw = b"42 (a (weird) name) S 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 987654\n"
        self.assertEqual(parse_stat(raw), (b"S", 42, 42, b"987654"))
        self.assertIsNone(parse_stat(b"broken"))

    def test_managed_group_waitid_and_lost_ownership_skips_killpg(self) -> None:
        proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(10)"], start_new_session=True)
        grp = ManagedGroup(proc)
        self.assertEqual(grp.probe_ownership(), "live")
        self.assertTrue(stop_managed_groups([grp], grace_s=0.3, deadline=time.monotonic() + 2.0))
        self.assertEqual(grp.probe_ownership(), "reaped")

        # Lost ownership (already reaped externally) must NEVER call killpg and must return False.
        proc2 = subprocess.Popen([sys.executable, "-c", "pass"], start_new_session=True)
        proc2.wait(timeout=2.0)
        grp2 = ManagedGroup(proc2)
        with mock.patch("os.killpg") as killpg_mock:
            ok = stop_managed_groups([grp2], grace_s=0.1, deadline=time.monotonic() + 1.0)
        self.assertFalse(ok)
        self.assertTrue(grp2.lost_ownership)
        killpg_mock.assert_not_called()

    def test_stream_environ_over_256kib_and_eacces(self) -> None:
        env_p = self.tmp / "environ"
        pad = b"BIG=" + b"X" * (300 << 10) + b"\0"
        env_p.write_bytes(pad + b"KMSCUA_APP_ID=abc\0XDG_RUNTIME_DIR=/tmp/rt\0")
        self.assertTrue(stream_environ_has_markers(env_p, b"KMSCUA_APP_ID=abc", b"XDG_RUNTIME_DIR=/tmp/rt"))
        self.assertFalse(stream_environ_has_markers(env_p, b"KMSCUA_APP_ID=other", b"XDG_RUNTIME_DIR=/tmp/rt"))
        os.chmod(env_p, 0o000)
        try:
            if os.getuid() != 0:
                with self.assertRaises(ProcInspectError):
                    stream_environ_has_markers(env_p, b"KMSCUA_APP_ID=abc", b"XDG_RUNTIME_DIR=/tmp/rt")
        finally:
            os.chmod(env_p, 0o600)

    def test_linux_515_tegra_zombie_eacces_vs_live_siblings(self) -> None:
        proc_root = self.tmp / "proc"
        uid = os.getuid()
        # PID 500: whole-process zombie whose environ raises EACCES (Linux 5.15 Tegra!)
        p500 = proc_root / "500"
        p500.mkdir(parents=True)
        (p500 / "stat").write_bytes(_fake_stat(500, state="Z", start=111))
        (p500 / "environ").write_bytes(b"")
        os.chmod(p500 / "environ", 0o000)

        # Case 1 (Linux < 6.9): pidfd_open -> ESRCH => classified "dead", match returns None without error!
        se_esrch = SysEnv(proc_root=proc_root, uid=uid, pidfd_open=lambda _p, _f: (_ for _ in ()).throw(OSError(errno.ESRCH, "gone")))
        self.assertEqual(_classify_zombie_thread_group(500, b"111", uid=uid, sys_env=se_esrch, strict=True), "dead")
        self.assertIsNone(match_session_orphan(500, uid=uid, want_id=b"KMSCUA_APP_ID=a", want_rt=b"XDG_RUNTIME_DIR=/r", sys_env=se_esrch, strict=True))

        # Case 2 (Linux >= 6.9): pidfd_open returns POLLIN-ready fd => "dead".
        r_fd, w_fd = os.pipe()
        os.write(w_fd, b"x")
        try:
            se_ready = SysEnv(proc_root=proc_root, uid=uid, pidfd_open=lambda _p, _f: os.dup(r_fd))
            self.assertEqual(_classify_zombie_thread_group(500, b"111", uid=uid, sys_env=se_ready, strict=True), "dead")
            self.assertIsNone(match_session_orphan(500, uid=uid, want_id=b"KMSCUA_APP_ID=a", want_rt=b"XDG_RUNTIME_DIR=/r", sys_env=se_ready, strict=True))
        finally:
            os.close(r_fd)
            os.close(w_fd)

        # Case 3: Zombie leader with LIVE sibling threads (unready pidfd) => "live_siblings", FAILS CLOSED!
        r2, w2 = os.pipe()
        try:
            se_live = SysEnv(proc_root=proc_root, uid=uid, pidfd_open=lambda _p, _f: os.dup(r2))
            self.assertEqual(_classify_zombie_thread_group(500, b"111", uid=uid, sys_env=se_live, strict=True), "live_siblings")
            with self.assertRaises(ProcInspectError):
                match_session_orphan(500, uid=uid, want_id=b"KMSCUA_APP_ID=a", want_rt=b"XDG_RUNTIME_DIR=/r", sys_env=se_live, strict=True)
        finally:
            os.close(r2)
            os.close(w2)

        # Case 4: Live (non-zombie) process with EACCES environ is NEVER treated as dead!
        p501 = proc_root / "501"
        p501.mkdir()
        (p501 / "stat").write_bytes(_fake_stat(501, state="S", start=222))
        (p501 / "environ").write_bytes(b"")
        os.chmod(p501 / "environ", 0o000)
        try:
            if uid != 0:
                with self.assertRaises(ProcInspectError):
                    match_session_orphan(501, uid=uid, want_id=b"KMSCUA_APP_ID=a", want_rt=b"XDG_RUNTIME_DIR=/r", sys_env=se_esrch, strict=True)
        finally:
            os.chmod(p500 / "environ", 0o600)
            os.chmod(p501 / "environ", 0o600)

    def test_retained_pidfd_sweep_kills_process_that_becomes_unreadable_after_term(self) -> None:
        proc_root = self.tmp / "proc-sweep"
        pdir = proc_root / "777"
        pdir.mkdir(parents=True)
        (pdir / "stat").write_bytes(_fake_stat(777, state="S", start=555))
        (pdir / "environ").write_bytes(b"KMSCUA_APP_ID=sess1\0XDG_RUNTIME_DIR=/tmp/r1\0")

        r_fd, w_fd = os.pipe()
        signals_sent: list[int] = []

        def fake_open(pid: int, _flags: int) -> int:
            self.assertEqual(pid, 777)
            return os.dup(r_fd)

        def fake_send(_pfd: int, sig: int) -> None:
            signals_sent.append(sig)
            if sig == signal.SIGTERM:
                # Simulate target clearing environ / setting PR_SET_DUMPABLE=0 after SIGTERM!
                (pdir / "environ").write_bytes(b"CLEARED=1\0")
            elif sig == signal.SIGKILL:
                os.write(w_fd, b"X")  # Make retained pidfd POLLIN-ready!
                shutil.rmtree(pdir)

        try:
            se = SysEnv(proc_root=proc_root, uid=os.getuid(), pidfd_open=fake_open, pidfd_send=fake_send)
            ok = sweep_session_orphans(
                "sess1", Path("/tmp/r1"), grace_s=0.05, deadline=time.monotonic() + 2.0, sys_env=se, require_pidfd=True
            )
            self.assertTrue(ok)
            self.assertIn(signal.SIGTERM, signals_sent)
            self.assertIn(signal.SIGKILL, signals_sent)
        finally:
            os.close(r_fd)
            os.close(w_fd)

    def test_registered_runs_handshake_and_stop_all(self) -> None:
        sock_p = self.tmp / "reg.sock"
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(str(sock_p))
        listener.listen(2)
        peer_code = (
            "import socket, sys, time\n"
            "s = socket.socket(socket.AF_UNIX)\n"
            "s.connect(sys.argv[1])\n"
            "buf = b''\n"
            "while not buf.endswith(b'\\n'): buf += s.recv(64)\n"
            "assert buf.startswith(b'?')\n"
            "s.sendall(buf[1:])\n"
            "s.shutdown(socket.SHUT_WR)\n"
            "time.sleep(30)\n"
        )
        proc = subprocess.Popen([sys.executable, "-c", peer_code, str(sock_p)], start_new_session=True)
        regs = RegisteredRuns()
        try:
            listener.settimeout(3.0)
            srv_s, _ = listener.accept()
            with srv_s:
                regs.register(
                    srv_s,
                    scope_unit=None,
                    send_fn=lambda c, p, d: sendall_bounded(c, p, deadline=d),
                    recv_fn=lambda c, lim, d: recv_until_eof_or_limit(c, lim, deadline=d),
                    check_live=lambda: None,
                )
            self.assertTrue(regs.stop_all(grace_s=0.3, deadline=time.monotonic() + 2.0))
            proc.wait(timeout=2.0)
        finally:
            regs.close_all()
            listener.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    unittest.main(verbosity=2)
