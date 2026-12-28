#!/usr/bin/env python3
"""Standalone offline test suite for `packaging/install.sh`."""
from __future__ import annotations

import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
INSTALL_SH = REPO_ROOT / "packaging" / "install.sh"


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

    def test_shell_syntax_zero_python_and_zero_test_hooks(self) -> None:
        for sh_bin in ("sh", "dash"):
            if shutil.which(sh_bin):
                res = subprocess.run([sh_bin, "-n", str(INSTALL_SH)], capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, f"{sh_bin} -n failed: {res.stderr}")
        src = INSTALL_SH.read_text()
        for forbidden in ("python3", "renameat2", "lib/kmscua/private-desktop", "pdlib", "_KMSCUA_TEST_", "stream.conf", "10-nvidia-card.conf", "cuad-virtual.service", "libseat-nonblock.so"):
            self.assertNotIn(forbidden, src, f"unexpected {forbidden!r} in install.sh")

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

    def test_private_only_prefix_with_spaces_single_binary_and_reinstall(self) -> None:
        pfx = self.tmp / "my prefix with spaces"
        r = self._run_install("--private-only", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("codex mcp add kmscua-private --", r.stdout)
        self.assertIn(f"'{pfx}/bin/cua'", r.stdout)

        cua_dst = pfx / "bin" / "cua"
        self.assertTrue(cua_dst.is_file() and not cua_dst.is_symlink())
        self.assertEqual(stat.S_IMODE(cua_dst.stat().st_mode), 0o755)
        self.assertFalse((pfx / "bin" / "cuad").exists())
        self.assertFalse((pfx / "lib").exists())
        self.assertEqual([p.name for p in (pfx / "bin").iterdir()], ["cua"])

        # Sibling files (like libseat-nonblock.so) and legacy trees survive reinstall untouched.
        (pfx / "lib" / "kmscua").mkdir(parents=True)
        sibling = pfx / "lib" / "kmscua" / "libseat-nonblock.so"
        sibling.write_bytes(b"SENTINEL_SEAT")
        fake_cua_v2 = self.tmp / "fake-cua-v2"
        fake_cua_v2.write_text("#!/bin/sh\necho fake-cua-v2\n")
        os.chmod(fake_cua_v2, 0o755)

        # Concurrent reinstalls serialize cleanly under prefix flock.
        env = dict(os.environ, KMSCUA_PREBUILT_CUA=str(fake_cua_v2))
        env.pop("SUDO_USER", None)
        p1 = subprocess.Popen([str(INSTALL_SH), "--private-only", "--prefix", str(pfx)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        p2 = subprocess.Popen([str(INSTALL_SH), "--private-only", "--prefix", str(pfx)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        _, err1 = p1.communicate(timeout=20)
        _, err2 = p2.communicate(timeout=20)
        self.assertEqual(p1.returncode, 0, err1)
        self.assertEqual(p2.returncode, 0, err2)
        self.assertEqual(cua_dst.read_text(), fake_cua_v2.read_text())
        self.assertEqual(sibling.read_bytes(), b"SENTINEL_SEAT")
        self.assertEqual([p.name for p in (pfx / "bin").iterdir()], ["cua"])

    def test_with_tablet_installs_lib_kmscua_tablet_so_and_cleans_tempdir(self) -> None:
        has_wlr = subprocess.run(["pkg-config", "--exists", "wlroots-0.20", "wayland-server"], check=False).returncode == 0
        if not has_wlr:
            self.skipTest("wlroots-0.20 pkg-config unavailable")
        before_tmps = set(Path("/tmp").glob("kmscua-tablet-build.*"))
        pfx = self.tmp / "tablet prefix"
        r = self._run_install("--private-only", "--with-tablet", "--prefix", str(pfx), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertEqual(r.returncode, 0, r.stderr)
        tso = pfx / "lib" / "kmscua" / "tablet.so"
        self.assertTrue(tso.is_file() and not tso.is_symlink())
        self.assertEqual(stat.S_IMODE(tso.stat().st_mode), 0o644)
        self.assertEqual([p.name for p in (pfx / "lib" / "kmscua").iterdir()], ["tablet.so"])
        self.assertEqual(set(Path("/tmp").glob("kmscua-tablet-build.*")) - before_tmps, set())

    def test_refuses_symlinks_and_writable_destinations(self) -> None:
        p1 = self.tmp / "sym-cua"
        (p1 / "bin").mkdir(parents=True)
        victim = self.tmp / "victim"
        victim.write_text("KEEP")
        (p1 / "bin" / "cua").symlink_to(victim)
        r1 = self._run_install("--private-only", "--prefix", str(p1), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertNotEqual(r1.returncode, 0)
        self.assertEqual(victim.read_text(), "KEEP")

        p2 = self.tmp / "sym-tab"
        (p2 / "lib" / "kmscua").mkdir(parents=True)
        (p2 / "lib" / "kmscua" / "tablet.so").symlink_to(victim)
        r2 = self._run_install("--private-only", "--with-tablet", "--prefix", str(p2), extra_env={"KMSCUA_PREBUILT_CUA": str(self.fake_cua)})
        self.assertNotEqual(r2.returncode, 0)
        self.assertIn("symlink", r2.stderr.lower())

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
        for needle in (r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$", "getent passwd", "/dev/null", "systemctl daemon-reload", "systemctl enable --now cuad.service", "id -G", "usermod -aG kmscua"):
            self.assertIn(needle, src)
        pat = re.compile(r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$")
        for good in ("root", "alice", "_svc", "user-1.a", "host$"):
            self.assertIsNotNone(pat.fullmatch(good), good)
        for bad in ("", "1bad", "../root", "a b", "foo;bar", "a\nb", "-flag"):
            self.assertIsNone(pat.fullmatch(bad), bad)


if __name__ == "__main__":
    unittest.main(verbosity=2)
