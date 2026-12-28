"""Offline unit tests for `pdlib.bootstrap`, `pdlib.paths`, and `pdlib.env`."""
from __future__ import annotations

import errno
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

PD_DIR = Path(__file__).resolve().parent.parent
if str(PD_DIR) not in sys.path:
    sys.path.insert(0, str(PD_DIR))

from pdlib.env import (
    build_guest_env,
    has_file_capabilities,
    parse_memory_limit,
    read_elf64_pt_interp,
    sway_launch_argv,
    validate_app_env,
)
from pdlib.paths import (
    MAX_UNIX_PATH,
    MAX_XDG_RUNTIME_BASE,
    _usable_xdg_runtime_base,
    allocate_lazy_session_dir,
    allocate_runtime_and_home,
    bind_pinned_socket,
    check_unix_path,
    open_pinned_socket,
    open_session_dir,
    validate_local_deps_usr,
    validate_tablet_preload,
)


def _stage_helper_copy(dst: Path) -> None:
    dst.mkdir(mode=0o755)
    (dst / "pdlib").mkdir(mode=0o755)
    for name in ("start", "control", "view", "pointer.py", "tablet.py"):
        shutil.copy2(PD_DIR / name, dst / name)
    for sub in (PD_DIR / "pdlib").glob("*.py"):
        shutil.copy2(sub, dst / "pdlib" / sub.name)


def _fake_elf64(interp: bytes) -> bytes:
    phoff, phent, phnum = 64, 56, 1
    poff = 128
    ehdr = bytearray(64)
    ehdr[0:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<Q", ehdr, 32, phoff)
    struct.pack_into("<HH", ehdr, 54, phent, phnum)
    ph = bytearray(phent)
    struct.pack_into("<IIQQQQ", ph, 0, 3, 4, poff, 0, 0, len(interp))
    return bytes(ehdr) + bytes(ph) + bytes(poff - 64 - phent) + interp


class PathsAndEnvTests(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory(prefix="pd-paths-")
        self.tmp = Path(self._td.name)
        os.chmod(self.tmp, 0o755)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_bootstrap_isolation_shadow_re_and_fifo_nonblock(self) -> None:
        copy_dir = self.tmp / "helper"
        _stage_helper_copy(copy_dir)
        # B4: Sibling `re.py` and `json.py` must NEVER be imported on direct invocation (even without `-I`!).
        (copy_dir / "re.py").write_text("raise RuntimeError('SHADOWED_RE')\n")
        (copy_dir / "json.py").write_text("raise RuntimeError('SHADOWED_JSON')\n")
        r = subprocess.run([sys.executable, "-B", str(copy_dir / "control")], capture_output=True, text=True, timeout=5, check=False)
        self.assertIn("usage: control", r.stderr)
        self.assertNotIn("SHADOWED_RE", r.stderr)
        self.assertNotIn("SHADOWED_JSON", r.stderr)

        # Writable helper_dir must be refused.
        os.chmod(copy_dir, 0o777)
        try:
            r_w = subprocess.run([sys.executable, str(copy_dir / "control")], capture_output=True, text=True, timeout=5, check=False)
            self.assertNotEqual(r_w.returncode, 0)
            self.assertIn("untrusted", r_w.stderr)
        finally:
            os.chmod(copy_dir, 0o755)

        # B5: FIFO at later module (`pointer.py`) fails promptly via O_NONBLOCK without hanging!
        (copy_dir / "pointer.py").unlink()
        os.mkfifo(copy_dir / "pointer.py", 0o644)
        r_fifo_mod = subprocess.run([sys.executable, "-I", "-B", str(copy_dir / "start"), "--help"], capture_output=True, text=True, timeout=3, check=False)
        self.assertNotEqual(r_fifo_mod.returncode, 0)
        self.assertIn("untrusted", r_fifo_mod.stderr)

        # B5: FIFO at `pdlib/bootstrap.py` fails promptly via O_NONBLOCK without hanging!
        (copy_dir / "pdlib" / "bootstrap.py").unlink()
        os.mkfifo(copy_dir / "pdlib" / "bootstrap.py", 0o644)
        r_fifo_boot = subprocess.run([sys.executable, "-I", "-B", str(copy_dir / "control")], capture_output=True, text=True, timeout=3, check=False)
        self.assertNotEqual(r_fifo_boot.returncode, 0)
        self.assertIn("untrusted", r_fifo_boot.stderr)

        # Symlinked pdlib/bootstrap.py must be refused (O_NOFOLLOW).
        (copy_dir / "pdlib" / "bootstrap.py").unlink()
        real_b = copy_dir / "pdlib" / "real_boot.py"
        shutil.copy2(PD_DIR / "pdlib" / "bootstrap.py", real_b)
        (copy_dir / "pdlib" / "bootstrap.py").symlink_to(real_b)
        r_sym = subprocess.run([sys.executable, str(copy_dir / "control")], capture_output=True, text=True, timeout=5, check=False)
        self.assertNotEqual(r_sym.returncode, 0)

    def test_xdg_runtime_base_53_vs_54_byte_fallback(self) -> None:
        self.assertEqual(MAX_XDG_RUNTIME_BASE, 53)
        pad53 = 53 - len(str(self.tmp)) - 1
        pad54 = 54 - len(str(self.tmp)) - 1
        self.assertGreater(pad53, 0)
        d53 = self.tmp / ("x" * pad53)
        d54 = self.tmp / ("y" * pad54)
        d53.mkdir(mode=0o700)
        d54.mkdir(mode=0o700)
        self.assertEqual(len(os.fsencode(d53)), 53)
        self.assertEqual(len(os.fsencode(d54)), 54)
        with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": str(d53)}):
            self.assertEqual(_usable_xdg_runtime_base(), d53)
            rt, home = allocate_runtime_and_home()
            try:
                self.assertEqual(rt.path.parent, d53)
            finally:
                rt.remove_tree_if_same()
                home.remove_tree_if_same()
        with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": str(d54)}):
            self.assertIsNone(_usable_xdg_runtime_base())
            rt2, home2 = allocate_runtime_and_home()
            try:
                self.assertEqual(rt2.path.parent, Path("/tmp"))
            finally:
                rt2.remove_tree_if_same()
                home2.remove_tree_if_same()

    def test_unix_path_107_byte_multibyte_boundary(self) -> None:
        # 107 ASCII bytes passes; 108 fails.
        p107 = Path("/" + "a" * (MAX_UNIX_PATH - 1))
        self.assertEqual(len(check_unix_path(p107)), MAX_UNIX_PATH)
        with self.assertRaises(ValueError):
            check_unix_path(Path("/" + "a" * MAX_UNIX_PATH))
        # Multibyte UTF-8: '好' is 3 encoded bytes; 35*3 + 2 = 107 passes, 36*3 = 108 fails!
        self.assertEqual(len(check_unix_path(Path("/a" + "好" * 35))), 107)
        with self.assertRaises(ValueError):
            check_unix_path(Path("/" + "好" * 36))

    def test_owned_dir_lock_replacement_and_pinned_socket(self) -> None:
        sdir = self.tmp / "sess"
        od = open_session_dir(sdir, create=True, lock=True)
        try:
            self.assertTrue(od.created and od.locked and od.matches_path())
            with self.assertRaises(RuntimeError):
                open_session_dir(sdir, create=True, lock=True)
            sock, pin = bind_pinned_socket(od, "control.sock")
            try:
                self.assertTrue(pin.matches())
                # Existing entry refused on second bind.
                with self.assertRaises(RuntimeError):
                    bind_pinned_socket(od, "control.sock")
                # Replacing socket detects mismatch and preserves replacement on unlink_if_same!
                other = socket.socket(socket.AF_UNIX)
                try:
                    os.unlink(sdir / "control.sock")
                    other.bind(str(sdir / "control.sock"))
                    self.assertFalse(pin.matches())
                    self.assertFalse(pin.unlink_if_same())
                    self.assertTrue((sdir / "control.sock").exists())
                finally:
                    other.close()
            finally:
                sock.close()
        finally:
            od.close()
        # Allocate lazy dir and runtime/home cleanly and tear down.
        lazy = allocate_lazy_session_dir()
        rt, home = allocate_runtime_and_home()
        self.assertTrue(lazy.remove_empty_if_created())
        self.assertTrue(rt.remove_tree_if_same())
        self.assertTrue(home.remove_tree_if_same())
        self.assertFalse(lazy.path.exists() or rt.path.exists() or home.path.exists())

    def test_deps_and_tablet_preload_validation(self) -> None:
        h = self.tmp / "hroot"
        deps = h / ".deps"
        usr = deps / "usr"
        (usr / "bin").mkdir(parents=True)
        (usr / "lib").mkdir(parents=True)
        (usr / "bin" / "tool").write_text("#!/bin/sh\n")
        os.chmod(usr / "bin" / "tool", 0o755)
        tso = deps / "tablet.so"
        tso.write_bytes(b"\x7fELF")
        os.chmod(tso, 0o644)

        self.assertEqual(validate_local_deps_usr(usr), usr.resolve())
        self.assertEqual(validate_tablet_preload(tso), tso)

        # Writable helper root refused even if .deps is 0755!
        os.chmod(h, 0o777)
        try:
            with self.assertRaises(ValueError):
                validate_local_deps_usr(usr)
            with self.assertRaises(ValueError):
                validate_tablet_preload(tso)
        finally:
            os.chmod(h, 0o755)

        # Writable file inside .deps/usr/bin refused.
        os.chmod(usr / "bin" / "tool", 0o777)
        with self.assertRaises(ValueError):
            validate_local_deps_usr(usr)
        os.chmod(usr / "bin" / "tool", 0o755)

        # Symlink cycle inside .deps/usr/lib does not hang.
        (usr / "lib" / "loop").symlink_to(usr / "lib")
        self.assertEqual(validate_local_deps_usr(usr), usr.resolve())
        (usr / "lib" / "loop").unlink()

        # Symlinked tablet.so refused.
        real_so = deps / "real.so"
        shutil.move(tso, real_so)
        tso.symlink_to(real_so)
        with self.assertRaises(ValueError):
            validate_tablet_preload(tso)

        # Delimiter char ':' in canonical .deps/usr target refused.
        bad_target = self.tmp / "bad:dir"
        bad_target.mkdir()
        h2 = self.tmp / "h2"
        (h2 / ".deps").mkdir(parents=True)
        (h2 / ".deps" / "usr").symlink_to(bad_target)
        with self.assertRaises(ValueError):
            validate_local_deps_usr(h2 / ".deps" / "usr")

    def test_app_env_v1_and_guest_env(self) -> None:
        rt = self.tmp / "rt"
        home = self.tmp / "home"
        rt.mkdir(mode=0o700)
        home.mkdir(mode=0o700)
        socks = []
        for sname in ("wayland-1", "sway-ipc.sock", "bus"):
            s = socket.socket(socket.AF_UNIX)
            s.bind(str(rt / sname))
            socks.append(s)
        try:
            app_id = "0123456789abcdef" * 2
            good = {
                "v": 1, "id": app_id, "runtime": str(rt), "home": str(home),
                "wayland": "wayland-1", "sway": "sway-ipc.sock", "dbus": "bus",
                "display": ":1", "scope": f"cua-{app_id}.scope",
            }
            parsed = validate_app_env(json.dumps(good).encode())
            self.assertEqual(parsed["display"], ":1")
            for mut in (
                lambda d: d.update(v=True),
                lambda d: d.update(v=2),
                lambda d: d.pop("scope"),
                lambda d: d.update(scope="cua-wrong.scope"),
                lambda d: d.update(display="bad"),
                lambda d: d.update(wayland="../escape"),
            ):
                bad = dict(good)
                mut(bad)
                with self.assertRaises(ValueError):
                    validate_app_env(json.dumps(bad).encode())
            genv = build_guest_env(runtime=rt, home=home, local_deps=None, wayland_path=rt / "wayland-1", sway_path=rt / "sway-ipc.sock", display=":1", app_id=app_id, base_env={"PATH": "/usr/bin", "HTTP_PROXY": "http://bad"})
            self.assertNotIn("HTTP_PROXY", genv)
            self.assertNotIn("GDK_BACKEND", genv)
            self.assertEqual(genv["DISPLAY"], ":1")
        finally:
            for s in socks:
                s.close()

    def test_elf64_pt_interp_cap_drop_and_unsupported_gpu(self) -> None:
        fake_ld = self.tmp / "ld-linux.so"
        fake_ld.write_text("#!/bin/sh\nexit 0\n")
        os.chmod(fake_ld, 0o755)
        fake_sway = self.tmp / "fake-sway"
        fake_sway.write_bytes(_fake_elf64(os.fsencode(fake_ld) + b"\0"))
        os.chmod(fake_sway, 0o755)
        self.assertEqual(read_elf64_pt_interp(fake_sway), str(fake_ld))

        # No caps -> [real_sway, "--unsupported-gpu"]
        with mock.patch("pdlib.env.has_file_capabilities", return_value=False):
            argv = sway_launch_argv(str(fake_sway))
        self.assertEqual(argv, [str(fake_sway.resolve()), "--unsupported-gpu"])

        # With caps -> [real_ld, "--argv0", "sway", real_sway, "--unsupported-gpu"]
        with mock.patch("pdlib.env.has_file_capabilities", return_value=True):
            argv_cap = sway_launch_argv(str(fake_sway), runner=lambda *a, **k: b"sway 1.9")
        self.assertEqual(argv_cap, [str(fake_ld.resolve()), "--argv0", "sway", str(fake_sway.resolve()), "--unsupported-gpu"])

        # ENOSYS on xattr fails closed when require_cap_drop=True!
        with mock.patch("os.getxattr", side_effect=OSError(errno.ENOSYS, "no")), mock.patch("os.listxattr", side_effect=OSError(errno.ENOSYS, "no")):
            with self.assertRaises(RuntimeError):
                has_file_capabilities(fake_sway, require_cap_drop=True)
            self.assertFalse(has_file_capabilities(fake_sway, require_cap_drop=False))

    def test_parse_memory_limit(self) -> None:
        self.assertEqual(parse_memory_limit("512M"), ("512M", 512 << 20))
        self.assertEqual(parse_memory_limit("4G"), ("4G", 4 << 30))
        self.assertEqual(parse_memory_limit("0", allow_zero=True), ("0", 0))
        for bad in ("", "0", "-1G", "512K", "99999G", "1.5G"):
            with self.assertRaises(ValueError):
                parse_memory_limit(bad)


if __name__ == "__main__":
    unittest.main(verbosity=2)
