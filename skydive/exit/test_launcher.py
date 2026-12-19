"""Use a fake ssh process. Syntax-check the remote scripts without running them."""
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory
import unittest


class LauncherTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        directory = Path(temp.name)
        mock = directory / "mock"
        mock.write_text("""#!/bin/sh
set -eu
for arg in "$@"; do
    printf '%s\\n' "$arg"
done
printf '%s\\n' "$arg" | /bin/sh -n
cat
""")
        mock.chmod(0o755)
        launcher = Path(__file__).with_name("cua-pion-ssh").read_text()
        self.assertEqual(launcher.count("/usr/bin/ssh"), 1)
        self.command = directory / "launcher"
        self.command.write_text(launcher.replace("/usr/bin/ssh", str(mock)))
        self.command.chmod(0o755)
        (directory / "cua-pion-exit-v1").write_bytes(b"binary")
        self.args = ["test-alias", "127.0.0.1:1080", "8.8.8.8", "1.1.1.1:3478"]

    def test_invalid_arguments(self):
        for index, invalid in enumerate([
            ["", "-F", "a/b", "a;b", "user@host", "a b"],
            ["localhost:8", "::1:8", "127.1:8", "127.0.0.1:0", "127.0.0.1:65536",
             "127.0.0.256:8", "127.0.0.1:08", "127.0.0.1:8;:", "10.0.0.1:8"],
            ["1.2.3.4:22", "1.2.3.4;:", "badname"],
            ["example.org:8", "1.1.1.1:8;:", "1.1.1.1:0"],
        ]):
            for value in invalid:
                args = self.args.copy()
                args[index] = value
                result = run([self.command, *args], input=b"", capture_output=True)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, b"")

    def test_transport(self):
        for deploy in (True, False):
            args = ["--deploy", *self.args[:2]] if deploy else self.args
            result = run([self.command, *args], env={}, input=b"KSP1", capture_output=True, check=True)
            options = result.stdout.decode().splitlines()
            for option in ["StrictHostKeyChecking=yes", "ControlPath=none", "BatchMode=yes",
                           "IdentityAgent=none", "ClearAllForwardings=yes", "-a",
                           "ProxyCommand=/usr/bin/ncat --proxy 127.0.0.1:1080 --proxy-type socks5 --proxy-dns remote %h %p"]:
                self.assertIn(option, options)
            if deploy:
                self.assertEqual(options[-1], "binary")
            else:
                self.assertIn(b"/usr/bin/setpriv --reuid=65534 --regid=65534", result.stdout)
                self.assertIn(b"cua-pion-exit-v1 8.8.8.8 1.1.1.1:3478", result.stdout)
                self.assertEqual(options[-1], "KSP1")


if __name__ == "__main__":
    unittest.main()
