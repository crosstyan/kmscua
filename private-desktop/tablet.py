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
        self._stop_fd = stop_fd if stop_fd is not None else -1
        self._stop_check = stop_check
        channel.setblocking(False)
        deadline = time.monotonic() + 5.0
        while True:
            if stop_check is not None and stop_check():
                raise RuntimeError("tablet cancelled: private desktop stopping")
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private tablet initialization timed out")
            rlist = [channel]
            if self._stop_fd >= 0:
                rlist.append(self._stop_fd)
            readable, _, _ = select.select(rlist, [], [], left)
            if stop_check is not None and stop_check():
                raise RuntimeError("tablet cancelled: private desktop stopping")
            if channel not in readable:
                continue
            try:
                ready = channel.recv(256)
            except BlockingIOError:
                continue
            if ready != b"ready":
                raise RuntimeError("private tablet did not initialize")
            break

    def _io_poll(self, payload: bytes, *, stop_fd: int, stop_check, releasing: bool) -> bytes:
        timeout_s = 0.35 if releasing else 2.0
        deadline = time.monotonic() + timeout_s
        while True:
            if not releasing and stop_check is not None and stop_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private tablet write timed out")
            rlist = [stop_fd] if (not releasing and stop_fd >= 0) else []
            readable, writable, _ = select.select(rlist, [self.channel], [], left)
            if readable and not releasing and stop_check is not None and stop_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            if self.channel not in writable:
                continue
            try:
                self.channel.send(payload)
                break
            except BlockingIOError:
                continue

        while True:
            if not releasing and stop_check is not None and stop_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private tablet ack timed out")
            rlist = [self.channel]
            if not releasing and stop_fd >= 0:
                rlist.append(stop_fd)
            readable, _, _ = select.select(rlist, [], [], left)
            if not releasing and stop_check is not None and stop_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            if self.channel not in readable:
                continue
            try:
                return self.channel.recv(256)
            except BlockingIOError:
                continue

    def send(self, event, *, stop_fd=None, stop_check=None, releasing=False):
        eff_fd = self._stop_fd if stop_fd is None else stop_fd
        eff_check = self._stop_check if stop_check is None else stop_check
        ack = self._io_poll(
            event.encode("ascii"),
            stop_fd=eff_fd,
            stop_check=eff_check,
            releasing=releasing,
        )
        if ack != b"ok":
            raise RuntimeError("private tablet rejected an event")

    def stroke(self, body, client, *, stop_fd=None, stop_check=None):
        eff_fd = self._stop_fd if stop_fd is None else stop_fd
        eff_check = self._stop_check if stop_check is None else stop_check
        eraser, samples = parse_stroke(body, self.width, self.height)
        peer = select.poll()
        peer.register(client, 0)
        if eff_fd is not None and eff_fd >= 0:
            peer.register(eff_fd, select.POLLIN)

        def wait_until(deadline):
            if eff_check is not None and eff_check():
                raise RuntimeError("pen cancelled: private desktop stopping")
            remaining = deadline - time.monotonic_ns()
            events = peer.poll(max(0, (remaining + 999_999) // 1_000_000))
            if events:
                if eff_check is not None and eff_check():
                    raise RuntimeError("pen cancelled: private desktop stopping")
                if eff_fd is not None and any(fd == eff_fd for fd, _ in events):
                    raise RuntimeError("pen cancelled: private desktop stopping")
                raise ConnectionError("pen cancelled: client disconnected")

        def send_live(ev: str) -> None:
            self.send(ev, stop_fd=eff_fd, stop_check=eff_check, releasing=False)

        tool = "eraser" if eraser else "pen"
        _, x, y, pressure, tx, ty = samples[0]
        wait_until(0)
        try:
            send_live(f"in {tool} {x / self.width} {y / self.height} {tx} {ty}")
            wait_until(time.monotonic_ns() + 30_000_000)
            send_live(f"down {pressure}")
            if len(samples) == 1:
                wait_until(time.monotonic_ns() + 40_000_000)
            else:
                start = time.monotonic_ns() + 16_000_000
                for t, x, y, pressure, tx, ty in samples[1:]:
                    wait_until(start + t * 1000)
                    send_live(f"move {x / self.width} {y / self.height} {pressure} {tx} {ty}")
                wait_until(time.monotonic_ns() + 20_000_000)
            send_live("up")
            wait_until(time.monotonic_ns() + 20_000_000)
            send_live("out")
            wait_until(time.monotonic_ns() + 35_000_000)
        except BaseException:
            with suppress(OSError, RuntimeError):
                self.send("cancel", stop_fd=eff_fd, stop_check=eff_check, releasing=True)
            raise
