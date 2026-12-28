"""Offline unit tests for `pdlib.scope` and `pdlib.server`."""
from __future__ import annotations

import array
import json
import os
import socket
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

from pdlib.paths import bind_pinned_socket, open_session_dir
from pdlib.procs import SysEnv
from pdlib.scope import (
    SCM_CREDENTIALS,
    SCM_RIGHTS,
    SO_PASSCRED,
    build_ready_line,
    cleanup_borrowed_if_outer_dead,
    cleanup_verified_scope,
    connect_pinned_seqpacket_relay,
    join_verified_scope,
    receive_relay_handles,
    scope_is_empty,
    strip_memory_args,
    validate_inner_ready_line,
    verify_scope_limits,
)
from pdlib.server import (
    EofMonitor,
    PreviewServer,
    SignalLatch,
    chord,
    count_sway_windows,
)


class ScopeAndServerTests(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory(prefix="pd-scope-")
        self.tmp = Path(self._td.name)
        os.chmod(self.tmp, 0o755)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_verify_scope_limits_capped_and_uncapped(self) -> None:
        proc_r = self.tmp / "proc"
        cg_r = self.tmp / "cg"
        (proc_r / "self").mkdir(parents=True)
        unit = "cua-0123456789abcdef0123456789abcdef.scope"
        rel = f"/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}"
        (proc_r / "self" / "cgroup").write_text(f"0::{rel}\n")
        cg_dir = cg_r / rel.lstrip("/")
        cg_dir.mkdir(parents=True)
        (cg_dir / "memory.max").write_text(f"{512 << 20}\n")
        (cg_dir / "memory.swap.max").write_text("0\n")
        se = SysEnv(proc_root=proc_r, cgroup_root=cg_r)

        got_rel, got_max, got_swap = verify_scope_limits(unit, 512 << 20, 0, sys_env=se)
        self.assertEqual((got_rel, got_max, got_swap), (rel, 512 << 20, 0))
        with self.assertRaises(RuntimeError):
            verify_scope_limits(unit, 256 << 20, 0, sys_env=se)
        with self.assertRaises(RuntimeError):
            verify_scope_limits(unit, None, None, sys_env=se)

        (cg_dir / "memory.max").write_text("max\n")
        self.assertEqual(verify_scope_limits(unit, None, None, sys_env=se), (rel, None, None))
        with self.assertRaises(RuntimeError):
            verify_scope_limits(unit, 512 << 20, None, sys_env=se)

    def test_join_verified_scope_and_oom_policy(self) -> None:
        proc_r = self.tmp / "proc"
        cg_r = self.tmp / "cg"
        unit = "cua-0123456789abcdef0123456789abcdef.scope"
        rel = f"/user.slice/{unit}"
        (proc_r / "4242").mkdir(parents=True)
        (proc_r / "4242" / "cgroup").write_text(f"0::{rel}\n")
        (proc_r / "self").mkdir(parents=True)
        (proc_r / "self" / "cgroup").write_text(f"0::{rel}\n")
        cg_dir = cg_r / rel.lstrip("/")
        cg_dir.mkdir(parents=True)
        (cg_dir / "cgroup.procs").write_text("")
        (cg_dir / "memory.max").write_text("max\n")
        se = SysEnv(proc_root=proc_r, cgroup_root=cg_r, uid=os.getuid())

        sdir = open_session_dir(self.tmp / "s", create=True, lock=True)
        sock, pin = bind_pinned_socket(sdir, "control.sock")
        try:
            with mock.patch("pdlib.scope.raise_oom_score_adj") as oom_mock:
                join_verified_scope(unit, 4242, pin, memory_capped=False, sys_env=se)
                oom_mock.assert_not_called()
            (cg_dir / "memory.max").write_text(f"{512 << 20}\n")
            with mock.patch("pdlib.scope.raise_oom_score_adj") as oom_mock:
                join_verified_scope(unit, 4242, pin, memory_capped=True, sys_env=se)
                oom_mock.assert_called_once_with(300)
        finally:
            pin.close()
            sock.close()
            sdir.close()

    def test_scope_is_empty_and_cleanup(self) -> None:
        cg = self.tmp / "scope-cg"
        cg.mkdir()
        (cg / "cgroup.events").write_text("populated 1\n")
        (cg / "cgroup.procs").write_text("123\n")
        self.assertFalse(scope_is_empty(cg))
        (cg / "cgroup.events").write_text("populated 0\n")
        (cg / "cgroup.procs").write_text("")
        self.assertTrue(scope_is_empty(cg))
        self.assertTrue(cleanup_verified_scope("cua-x.scope", cg, systemctl="/bin/true", deadline=time.monotonic() + 1.0))

    def test_relay_fd_transfer_and_no_fd_leak_on_error(self) -> None:
        sdir = open_session_dir(self.tmp / "rs", create=True, lock=True)
        rt = open_session_dir(self.tmp / "rrt", create=True, lock=True, check_sockets=False)
        home = open_session_dir(self.tmp / "rhome", create=True, lock=True, check_sockets=False)
        cs, cp = bind_pinned_socket(sdir, "control.sock")
        ps, pp = bind_pinned_socket(sdir, "preview.sock")
        outer, inner = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        latch = SignalLatch()
        try:
            def responder() -> None:
                hello = json.loads(outer.recv(4096))
                self.assertEqual(hello["token"], "tok1234567890abc")
                ack = json.dumps(
                    {
                        "type": "ack", "dir": str(sdir.path), "dir_id": [sdir.dev, sdir.ino],
                        "control_id": [cp.dev, cp.ino], "preview_id": [pp.dev, pp.ino],
                        "runtime": str(rt.path), "runtime_id": [rt.dev, rt.ino],
                        "home": str(home.path), "home_id": [home.dev, home.ino],
                    }
                ).encode()
                outer.sendmsg([ack], [(socket.SOL_SOCKET, SCM_RIGHTS, array.array("i", [cs.fileno(), ps.fileno()]))])

            t = threading.Thread(target=responder, daemon=True)
            t.start()
            got = receive_relay_handles(inner, token="tok1234567890abc", unit="cua-x.scope", latch=latch)
            t.join(timeout=2.0)
            self.assertEqual(got[0].path, sdir.path)
            ready = build_ready_line(session_dir=sdir, control_dev=cp.dev, control_ino=cp.ino, width=640, height=480, tablet=False, xwayland=True)
            self.assertEqual(validate_inner_ready_line(ready, session_dir=sdir, control_pin=cp, width=640, height=480, tablet=False, xwayland=True), ready)
            for obj in got[:7]:
                obj.close()

            # B1: Production path-relay ordering — outer accepts & closes listener (WITHOUT unlinking),
            # inner pauses right after connect() before require_match(), then sends hello, and ONLY
            # AFTER hello passes does outer unlink `.relay-*.sock` and send ack!
            rl, rpin = bind_pinned_socket(rt, ".relay-test.sock", sock_type=socket.SOCK_SEQPACKET)
            rl.setsockopt(socket.SOL_SOCKET, SO_PASSCRED, 1)
            rl.listen(1)
            accepted_and_closed = threading.Event()
            try:
                def path_responder() -> None:
                    conn, _ = rl.accept()
                    rl.close()
                    accepted_and_closed.set()
                    with conn:
                        conn.setsockopt(socket.SOL_SOCKET, SO_PASSCRED, 1)
                        msg, anc, _, _ = conn.recvmsg(4096, socket.CMSG_SPACE(12))
                        self.assertEqual(json.loads(msg)["token"], "tok_path_1234567")
                        self.assertTrue(any(cl == socket.SOL_SOCKET and ct == SCM_CREDENTIALS for cl, ct, _ in anc))
                        # Deferred unlink happens here (after authenticated hello, before ack!).
                        self.assertTrue(rpin.unlink_if_same())
                        ack = json.dumps(
                            {
                                "type": "ack", "dir": str(sdir.path), "dir_id": [sdir.dev, sdir.ino],
                                "session_created": False,
                                "control_id": [cp.dev, cp.ino], "preview_id": [pp.dev, pp.ino],
                                "runtime": str(rt.path), "runtime_id": [rt.dev, rt.ino],
                                "home": str(home.path), "home_id": [home.dev, home.ino],
                            }
                        ).encode()
                        conn.sendmsg([ack], [(socket.SOL_SOCKET, SCM_RIGHTS, array.array("i", [cs.fileno(), ps.fileno()]))])

                tp = threading.Thread(target=path_responder, daemon=True)
                tp.start()
                orig_req = type(rpin).require_match

                def paused_require_match(self_pin, *a, **k):
                    self.assertTrue(accepted_and_closed.wait(timeout=2.0))
                    return orig_req(self_pin, *a, **k)

                with mock.patch.object(type(rpin), "require_match", paused_require_match):
                    inner_path_sock = connect_pinned_seqpacket_relay(rpin.path, [rpin.dev, rpin.ino])
                try:
                    got_p = receive_relay_handles(inner_path_sock, token="tok_path_1234567", unit="cua-p.scope", latch=latch)
                finally:
                    inner_path_sock.close()
                tp.join(timeout=2.0)
                self.assertEqual(got_p[0].path, sdir.path)
                self.assertFalse(got_p[7])
                for obj in got_p[:7]:
                    obj.close()
                self.assertFalse(rpin.path.exists())
            finally:
                rl.close()
                rpin.close()

            # Invalid FD count closes received FD without leaking!
            o2, i2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            try:
                fds_before = len(os.listdir("/proc/self/fd"))
                def bad_resp() -> None:
                    o2.recv(4096)
                    o2.sendmsg([b'{"type":"ack"}'], [(socket.SOL_SOCKET, SCM_RIGHTS, array.array("i", [cs.fileno()]))])
                t2 = threading.Thread(target=bad_resp, daemon=True)
                t2.start()
                with self.assertRaises(RuntimeError):
                    receive_relay_handles(i2, token="tok", unit="u", latch=latch)
                t2.join(timeout=2.0)
                self.assertEqual(len(os.listdir("/proc/self/fd")), fds_before)
            finally:
                o2.close()
                i2.close()
        finally:
            latch.close()
            outer.close()
            inner.close()
            cp.close()
            pp.close()
            cs.close()
            ps.close()
            sdir.close()
            rt.close()
            home.close()

    def test_eof_monitor_and_signal_latch(self) -> None:
        r_fd, w_fd = os.pipe()
        latch = SignalLatch()
        mon = EofMonitor(r_fd, latch)
        try:
            self.assertFalse(latch.stopping())
            os.close(w_fd)
            until = time.monotonic() + 2.0
            while not latch.stopping() and time.monotonic() < until:
                time.sleep(0.01)
            self.assertTrue(latch.eof_seen)
            self.assertEqual(latch.stop_exit_code(), 0)
        finally:
            mon.close()
            latch.close()

    def test_preview_server_single_reaper_on_timeout(self) -> None:
        fake_bin = self.tmp / "bin"
        fake_bin.mkdir()
        pid_f = self.tmp / "grim.pid"
        (fake_bin / "grim").write_text(f"#!{sys.executable}\nimport os, time\nopen({str(pid_f)!r}, 'w').write(str(os.getpid()))\ntime.sleep(30)\n")
        os.chmod(fake_bin / "grim", 0o755)
        sock_p = self.tmp / "prev.sock"
        srv = socket.socket(socket.AF_UNIX)
        srv.bind(str(sock_p))
        srv.listen(2)
        env = dict(os.environ, PATH=f"{fake_bin}:{os.environ.get('PATH', '')}")
        ps = PreviewServer(srv, env)
        unblock = threading.Event()
        in_stop = threading.Event()
        threads: list[int] = []
        import pdlib.server as srv_mod
        real_stop = srv_mod.stop_managed_groups

        def stalled_stop(groups, **kw):
            threads.append(threading.get_ident())
            in_stop.set()
            unblock.wait(timeout=2.0)
            return real_stop(groups, **kw)

        cli = socket.socket(socket.AF_UNIX)
        try:
            with mock.patch.object(srv_mod, "stop_managed_groups", side_effect=stalled_stop):
                ps.start()
                cli.connect(str(sock_p))
                until = time.monotonic() + 3.0
                while not pid_f.is_file() or not pid_f.read_text().strip():
                    self.assertLess(time.monotonic(), until)
                    time.sleep(0.01)
                self.assertFalse(ps.stop(time.monotonic() + 0.1))
                self.assertTrue(in_stop.wait(timeout=1.0))
                self.assertEqual(len(threads), 1)
                self.assertNotIn(threading.get_ident(), threads)
        finally:
            unblock.set()
            cli.close()
            ps._thread.join(timeout=2.0)

    def test_strip_memory_args_chord_and_window_count(self) -> None:
        self.assertEqual(
            strip_memory_args(["/d", "--memory-max", "512M", "--memory-swap-max=0", "--", "prog", "--memory-max", "1G"]),
            ["/d", "--", "prog", "--memory-max", "1G"],
        )
        self.assertEqual(chord("ctrl+enter"), ["-M", "ctrl", "-k", "Return"])
        self.assertEqual(chord("super+a", x11=True), "Super_L+a")
        tree = {
            "type": "root",
            "nodes": [{"type": "output", "nodes": [{"type": "workspace", "nodes": [{"type": "con", "id": 7, "pid": 123}], "floating_nodes": [{"type": "floating_con", "id": 8, "window": 99}]}]}],
        }
        self.assertEqual(count_sway_windows(tree), 2)
        with self.assertRaises(RuntimeError):
            count_sway_windows({"type": "root", "nodes": [{"type": "output", "pid": 1, "nodes": []}]})

    def test_cleanup_borrowed_if_outer_dead_respects_lock_and_created_flag(self) -> None:
        from pdlib.paths import open_pinned_socket

        # Case 1: Outer still holds lock -> inner does NOT remove anything.
        s1 = open_session_dir(self.tmp / "s1", create=True, lock=True)
        rt1 = open_session_dir(self.tmp / "rt1", create=True, lock=True, check_sockets=False)
        h1 = open_session_dir(self.tmp / "h1", create=True, lock=True, check_sockets=False)
        cs1, cp1 = bind_pinned_socket(s1, "control.sock")
        ps1, pp1 = bind_pinned_socket(s1, "preview.sock")
        try:
            b_s1 = open_session_dir(s1.path, create=False, lock=False)
            b_rt1 = open_session_dir(rt1.path, create=False, lock=False, check_sockets=False)
            b_h1 = open_session_dir(h1.path, create=False, lock=False, check_sockets=False)
            b_cp1 = open_pinned_socket(b_s1, "control.sock")
            b_pp1 = open_pinned_socket(b_s1, "preview.sock")
            cleanup_borrowed_if_outer_dead(b_s1, b_rt1, b_h1, b_cp1, b_pp1, session_created=True)
            self.assertTrue((s1.path / "control.sock").exists() and rt1.path.exists() and h1.path.exists())
        finally:
            cp1.close()
            pp1.close()
            cs1.close()
            ps1.close()
            s1.close()
            rt1.close()
            h1.close()

        # Case 2: Outer died (locks released) + session_created=False -> sockets/rt/home removed, caller DIR preserved!
        b_s2 = open_session_dir(s1.path, create=False, lock=False)
        b_rt2 = open_session_dir(rt1.path, create=False, lock=False, check_sockets=False)
        b_h2 = open_session_dir(h1.path, create=False, lock=False, check_sockets=False)
        b_cp2 = open_pinned_socket(b_s2, "control.sock")
        b_pp2 = open_pinned_socket(b_s2, "preview.sock")
        cleanup_borrowed_if_outer_dead(b_s2, b_rt2, b_h2, b_cp2, b_pp2, session_created=False)
        self.assertTrue(s1.path.is_dir())
        self.assertFalse((s1.path / "control.sock").exists() or (s1.path / "preview.sock").exists())
        self.assertFalse(rt1.path.exists() or h1.path.exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
