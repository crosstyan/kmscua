#!/usr/bin/env python3
"""Standalone offline test suite for `packaging/install.sh`."""
from __future__ import annotations

import os
import re
import shutil
import stat
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
INSTALL_SH = REPO_ROOT / "packaging" / "install.sh"
PDLIB_MODULES = ("__init__.py", "bootstrap.py", "paths.py", "env.py", "scope.py", "procs.py", "server.py")


class InstallShTests(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory(prefix="kmscua-inst-test-")
        self.tmp = Path(self._td.name)
        os.chmod(self.tmp, 0o755)
        self.fake_cua = self.tmp / "fake-cua"
        self.fake_cua.write_text("#!/bin/sh\necho fake-cua-v1\n")
        os.chmod(self.fake_cua, 0o755)

    def tearDown(self) -> None:
        self._td.cleanup()

    def _run_install(self, *args: str, extra_env: dict[str, str] | None = None, timeout: float = 30.0) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        env.pop("KMSCUA_PREBUILT_CUA", None)
        env.pop("SUDO_USER", None)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(INSTALL_SH), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )

    def test_shell_syntax_and_zero_test_hooks(self) -> None:
        for sh_bin in ("sh", "dash"):
            if shutil.which(sh_bin):
                res = subprocess.run([sh_bin, "-n", str(INSTALL_SH)], capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, f"{sh_bin} -n failed: {res.stderr}")
        src = INSTALL_SH.read_text()
        self.assertNotIn("_KMSCUA_TEST_", src)
        for untouched in ("stream.conf", "10-nvidia-card.conf", "cuad-virtual.service", "libseat-nonblock.so"):
            self.assertNotIn(untouched, src)

    def test_cli_validation_errors(self) -> None:
        for args, env in (
            (["--unknown-flag"], None),
            (["--private-only", "--prefix", "relative/path"], None),
            (["--private-only", "--prefix", "/tmp/a/../b"], None),
            (["--private-only", "--prefix", "/"], None),
            (["--prefix", str(self.tmp / "full-pfx")], None),
            (["--private-only", "--prefix", "/usr/local/kmscua-custom"], {"KMSCUA_PREBUILT_CUA": str(self.fake_cua)}),
            (["--prefix", "/usr/local"], {"KMSCUA_PREBUILT_CUA": str(self.fake_cua)}),
            (["--private-only", "--prefix", str(self.tmp / "sudo-pfx")], {"SUDO_USER": "alice", "KMSCUA_PREBUILT_CUA": str(self.fake_cua)}),
        ):
            r = self._run_install(*args, extra_env=env)
            self.assertEqual(r.returncode, 2, (args, r.returncode, r.stderr))

    def test_private_only_prefix_with_spaces_layout_and_reinstall(self) -> None:
        pfx = self.tmp / "my prefix with spaces"
        r = self._run_install("--private-only", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("codex mcp add kmscua-private --", r.stdout)
        self.assertIn(f"'{pfx}/bin/cua'", r.stdout)

        cua_dst = pfx / "bin" / "cua"
        self.assertTrue(cua_dst.is_file() and not cua_dst.is_symlink())
        self.assertEqual(stat.S_IMODE(cua_dst.stat().st_mode), 0o755)
        self.assertFalse((pfx / "bin" / "cuad").exists())

        helper_dir = pfx / "lib" / "kmscua" / "private-desktop"
        for exe in ("start", "control", "view"):
            p = helper_dir / exe
            self.assertTrue(p.is_file() and not p.is_symlink(), p)
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o755, p)
        for mod in ("pointer.py", "tablet.py"):
            p = helper_dir / mod
            self.assertTrue(p.is_file() and not p.is_symlink(), p)
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o644, p)
        for sub in PDLIB_MODULES:
            p = helper_dir / "pdlib" / sub
            self.assertTrue(p.is_file() and not p.is_symlink(), p)
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o644, p)
        self.assertFalse((helper_dir / "session.py").exists())
        # Verify no leftover staging directories.
        self.assertEqual([p.name for p in (pfx / "bin").iterdir()], ["cua"])
        self.assertEqual([p.name for p in (pfx / "lib" / "kmscua").iterdir()], ["private-desktop"])

        # Sentinel sibling file (like libseat-nonblock.so) must survive reinstall untouched.
        sibling = pfx / "lib" / "kmscua" / "libseat-nonblock.so"
        sibling.write_bytes(b"SENTINEL_SEAT")
        fake_cua_v2 = self.tmp / "fake-cua-v2"
        fake_cua_v2.write_text("#!/bin/sh\necho fake-cua-v2\n")
        os.chmod(fake_cua_v2, 0o755)
        r2 = self._run_install("--private-only", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(fake_cua_v2)})
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertEqual(cua_dst.read_text(), fake_cua_v2.read_text())
        self.assertEqual(sibling.read_bytes(), b"SENTINEL_SEAT")

        # Verify installed `control` executable boots cleanly from installed prefix!
        ctrl_out = subprocess.run([str(helper_dir / "control")], capture_output=True, text=True, timeout=5, check=False)
        self.assertIn("usage: control", ctrl_out.stderr)

    def test_atomic_exchange_under_concurrent_reader_and_parallel_installs(self) -> None:
        pfx = self.tmp / "concurrent-pfx"
        r0 = self._run_install("--private-only", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertEqual(r0.returncode, 0, r0.stderr)

        helper_dir = pfx / "lib" / "kmscua" / "private-desktop"
        stop_ev = threading.Event()
        missing: list[str] = []

        def reader() -> None:
            while not stop_ev.is_set():
                if not (helper_dir / "start").is_file() or not (helper_dir / "pdlib" / "bootstrap.py").is_file():
                    missing.append("missing-helper-during-swap")
                    break

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        try:
            # Launch two concurrent reinstalls against the same prefix!
            env = dict(os.environ, KMSCUA_PREBUILT_CUA=str(self.fake_cua))
            env.pop("SUDO_USER", None)
            p1 = subprocess.Popen([str(INSTALL_SH), "--private-only", "--prefix", str(pfx)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            p2 = subprocess.Popen([str(INSTALL_SH), "--private-only", "--prefix", str(pfx)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            out1, err1 = p1.communicate(timeout=20)
            out2, err2 = p2.communicate(timeout=20)
            self.assertEqual(p1.returncode, 0, err1)
            self.assertEqual(p2.returncode, 0, err2)
        finally:
            stop_ev.set()
            t.join(timeout=2.0)
        self.assertEqual(missing, [], "reader observed missing helper during atomic directory exchange!")
        self.assertFalse((helper_dir / "private-desktop").exists(), "nested helper dir after concurrent install!")
        self.assertEqual([p.name for p in (pfx / "lib" / "kmscua").iterdir()], ["private-desktop"])

        # Also exercise the renameat2 fallback directly (as used on Ubuntu 22.04 / coreutils 8.32).
        a, b = self.tmp / "ex-a", self.tmp / "ex-b"
        a.mkdir()
        b.mkdir()
        (a / "tag").write_text("A")
        (b / "tag").write_text("B")
        res_r2 = subprocess.run(
            ["python3", "-I", "-B", "-c",
             "import ctypes, os, sys; l=ctypes.CDLL(None,use_errno=True); l.renameat2.argtypes=[ctypes.c_int,ctypes.c_char_p,ctypes.c_int,ctypes.c_char_p,ctypes.c_uint]; l.renameat2.restype=ctypes.c_int; assert l.renameat2(-100,os.fsencode(sys.argv[1]),-100,os.fsencode(sys.argv[2]),2)==0",
             str(a), str(b)],
            check=False,
        )
        self.assertEqual(res_r2.returncode, 0)
        self.assertEqual((a / "tag").read_text(), "B")
        self.assertEqual((b / "tag").read_text(), "A")

    def test_with_tablet_builds_and_cleans_tempdir(self) -> None:
        has_wlr = subprocess.run(["pkg-config", "--exists", "wlroots-0.20", "wayland-server"], check=False).returncode == 0
        if not has_wlr:
            self.skipTest("wlroots-0.20 pkg-config unavailable")
        before_tmps = set(Path("/tmp").glob("kmscua-tablet-build.*"))
        pfx = self.tmp / "tablet-pfx"
        r = self._run_install("--private-only", "--with-tablet", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertEqual(r.returncode, 0, r.stderr)
        tso = pfx / "lib" / "kmscua" / "private-desktop" / ".deps" / "tablet.so"
        self.assertTrue(tso.is_file() and not tso.is_symlink())
        self.assertEqual(stat.S_IMODE(tso.stat().st_mode), 0o644)
        self.assertEqual(set(Path("/tmp").glob("kmscua-tablet-build.*")) - before_tmps, set())

    def test_refuses_symlinks_and_writable_destinations(self) -> None:
        # 1. Symlinked bin/cua target
        p1 = self.tmp / "sym-cua"
        (p1 / "bin").mkdir(parents=True)
        real_target = self.tmp / "victim"
        real_target.write_text("KEEP")
        (p1 / "bin" / "cua").symlink_to(real_target)
        r1 = self._run_install("--private-only", "--prefix", str(p1), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertNotEqual(r1.returncode, 0)
        self.assertEqual(real_target.read_text(), "KEEP")

        # 2. Symlinked private-desktop directory
        p2 = self.tmp / "sym-lib"
        (p2 / "lib" / "kmscua").mkdir(parents=True)
        victim_dir = self.tmp / "victim-dir"
        victim_dir.mkdir()
        (p2 / "lib" / "kmscua" / "private-desktop").symlink_to(victim_dir)
        r2 = self._run_install("--private-only", "--prefix", str(p2), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertNotEqual(r2.returncode, 0)
        self.assertIn("symlink", r2.stderr.lower())

        # 3. World-writable (and sticky 1777!) destination directory refused
        for mode in (0o777, 0o1777, 0o775):
            p3 = self.tmp / f"writable-{oct(mode)}"
            p3.mkdir()
            os.chmod(p3, mode)
            try:
                r3 = self._run_install("--private-only", "--prefix", str(p3), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
                self.assertNotEqual(r3.returncode, 0, oct(mode))
                self.assertIn("writable", r3.stderr.lower())
            finally:
                os.chmod(p3, 0o755)

    def test_login_and_systemd_guard_rules_present(self) -> None:
        src = INSTALL_SH.read_text()
        self.assertIn(r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$", src)
        self.assertIn("getent passwd", src)
        self.assertIn("/dev/null", src)
        self.assertIn("masked systemd", src)
        self.assertIn("systemctl daemon-reload", src)
        self.assertIn("systemctl enable --now cuad.service", src)
        self.assertIn("id -G", src)
        self.assertIn("usermod -aG kmscua", src)
        # Validate regex directly against good & bad usernames.
        pat = re.compile(r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$")
        for good in ("root", "alice", "_svc", "user-1.a", "host$"):
            self.assertIsNotNone(pat.fullmatch(good), good)
        for bad in ("", "1bad", "../root", "a b", "foo;bar", "a\nb", "-flag"):
            self.assertIsNone(pat.fullmatch(bad), bad)


if __name__ == "__main__":
    unittest.main(verbosity=2)
