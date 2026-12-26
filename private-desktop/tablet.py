import json
import select
import time
from contextlib import suppress

def parse_stroke(body, width, height):
    stroke = json.loads(body)
    if not isinstance(stroke, dict) or stroke.keys() != {"eraser", "samples"}:
        raise ValueError("pen expects eraser and samples")
    eraser, samples = stroke["eraser"], stroke["samples"]
    if type(eraser) is not bool or not isinstance(samples, list) or not 1 <= len(samples) <= 2300:
        raise ValueError("expected a boolean eraser and 1 to 2300 samples")
    previous = 0
    for i, sample in enumerate(samples):
        if not isinstance(sample, list) or len(sample) != 6:
            raise ValueError(f"samples[{i}] must contain time_us, x, y, pressure, tilt_x, tilt_y")
        t, x, y, pressure, tx, ty = sample
        if (
            any(type(v) is not int for v in (t, x, y, tx, ty))
            or not previous <= t <= 10_000_000
            or (i == 0 and t != 0)
            or not (0 <= x < width and 0 <= y < height)
            or type(pressure) not in (float, int)
            or not 0 <= pressure <= 1
            or not (-64 <= tx <= 63 and -64 <= ty <= 63)
        ):
            raise ValueError(f"invalid time, coordinate, pressure or tilt in samples[{i}]")
        previous = t
    return eraser, samples

class Tablet:
    def __init__(self, channel, width, height, *, stop_fd=None, stop_check=None):
        self.channel = channel
        self.width = width
        self.height = height
        deadline = time.monotonic() + 5.0
        while True:
            if stop_check is not None and stop_check():
                raise RuntimeError("tablet cancelled: private desktop stopping")
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private tablet initialization timed out")
            rlist = [channel]
            if stop_fd is not None and stop_fd >= 0:
                rlist.append(stop_fd)
            readable, _, _ = select.select(rlist, [], [], left)
            if stop_check is not None and stop_check():
                raise RuntimeError("tablet cancelled: private desktop stopping")
            if channel in readable:
                break
        channel.settimeout(1)
        if channel.recv(256) != b"ready":
            raise RuntimeError("private tablet did not initialize")

    def send(self, event):
        self.channel.sendall(event.encode("ascii"))
        if self.channel.recv(256) != b"ok":
            raise RuntimeError("private tablet rejected an event")

    def stroke(self, body, client, *, stop_fd=None, stop_check=None):
        eraser, samples = parse_stroke(body, self.width, self.height)
        peer = select.poll()
        peer.register(client, 0)
        if stop_fd is not None and stop_fd >= 0:
            peer.register(stop_fd, select.POLLIN)

        def wait_until(deadline):
            if stop_check is not None and stop_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            remaining = deadline - time.monotonic_ns()
            events = peer.poll(max(0, (remaining + 999_999) // 1_000_000))
            if events:
                if stop_check is not None and stop_check():
                    raise RuntimeError("pen cancelled: private desktop stopping")
                if stop_fd is not None and any(fd == stop_fd for fd, _ in events):
                    raise RuntimeError("pen cancelled: private desktop stopping")
                raise ConnectionError("pen cancelled: client disconnected")

        tool = "eraser" if eraser else "pen"
        _, x, y, pressure, tx, ty = samples[0]
        wait_until(0)
        try:
            self.send(f"in {tool} {x / self.width} {y / self.height} {tx} {ty}")
            wait_until(time.monotonic_ns() + 30_000_000)
            self.send(f"down {pressure}")
            if len(samples) == 1:
                wait_until(time.monotonic_ns() + 40_000_000)
            else:
                start = time.monotonic_ns() + 16_000_000
                for t, x, y, pressure, tx, ty in samples[1:]:
                    wait_until(start + t * 1000)
                    self.send(f"move {x / self.width} {y / self.height} {pressure} {tx} {ty}")
                wait_until(time.monotonic_ns() + 20_000_000)
            self.send("up")
            wait_until(time.monotonic_ns() + 20_000_000)
            self.send("out")
            wait_until(time.monotonic_ns() + 35_000_000)
        except BaseException:
            with suppress(OSError, RuntimeError):
                self.send("cancel")
            raise
