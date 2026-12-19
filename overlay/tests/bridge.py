"""Run only from headless.sh in its private session."""

import json
import os
import subprocess

assert os.environ.get("HOME") == "/tmp/home"
bridge = "/overlay/kmscua-overlay"
monitor = dict(type="monitor", connector="Meta-0", width=640, height=360)


def line(message):
    return json.dumps(message) + "\n"


def reject(*messages):
    result = subprocess.run([bridge], input="".join(map(line, messages)), text=True,
                            capture_output=True, timeout=5)
    assert result.returncode == 1 and not result.stdout, result


reject(dict(monitor, connector="missing"))
reject(dict(monitor, width=360))
reject(dict(monitor, connector="x" * 16384))
for controls_only in [False, True]:
    command = [bridge] if controls_only else [bridge, "--ack"]
    with subprocess.Popen(command, text=True, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, bufsize=1) as process:
        def send(**msg):
            process.stdin.write(line(msg))
            if not controls_only and msg["type"] != "monitor":
                expect("ok")

        def expect(action):
            received = process.stdout.readline()
            assert received == action + "\n", (received, action)

        send(**monitor, controls_only=controls_only)
        expect("ready")
        reject(monitor)  # Cannot take over the current owner's scene.
        if not controls_only:
            send(type="label", text="Hello <span>世界</span>")
            send(type="rect", x=10, y=10, width=100, height=60)
            send(type="arrow", x=10, y=10, end_x=110, end_y=70)
            send(type="ink", points=[[20, 20], [40, 10], [40, 70]])
        send(type="status", text="Running", paused=False)
        expect("pause")
        send(type="status", text="Paused", paused=True)
        expect("resume")
        send(type="clear")
        send(type="status", text="Stopping", paused=False)
        expect("stop")
        assert process.wait(timeout=3) == 0

# Closing stdin must release the D-Bus lease so a new client can connect.
for _ in range(2):
    result = subprocess.run([bridge], input=line(dict(monitor, connector="primary")),
                            text=True, capture_output=True, check=True, timeout=5)
    assert result.stdout == "ready\n", result
# Disabling the extension while idle must also send a stop request.
with subprocess.Popen([bridge], text=True, stdin=subprocess.PIPE,
                      stdout=subprocess.PIPE, bufsize=1) as process:
    process.stdin.write(line(monitor))
    assert process.stdout.readline() == "ready\n"
    subprocess.run(["gnome-extensions", "disable", "kmscua@kmscua.local"], check=True)
    assert process.stdout.readline() == "stop\n"
    assert process.wait(timeout=3) == 0
print("Headless GNOME overlay passed")
