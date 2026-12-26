import select
import socket
import struct
import time

DISPLAY, REGISTRY, MANAGER, POINTER, SYNC = range(1, 6)
INTERFACE = b"zwlr_virtual_pointer_manager_v1\0"
MOTION_ABSOLUTE, BUTTON, FRAME, AXIS_DISCRETE = 1, 2, 4, 7
BUTTONS = {"left": 272, "middle": 274, "right": 273}


def words(*values):
    return struct.pack(f"={len(values)}I", *(v & 0xFFFFFFFF for v in values))


class Pointer:
    def __init__(self, display, width, height, *, stop_fd=-1, stop_check=None):
        self.width, self.height = width, height
        self._stop_fd = stop_fd if stop_fd is not None else -1
        self._stop_check = stop_check
        self._releasing_button = False
        self.connection = socket.socket(socket.AF_UNIX)
        try:
            self._check_live()
            self.connection.setblocking(False)
            connect_deadline = time.monotonic() + 2.0
            try:
                self.connection.connect(display)
            except BlockingIOError:
                while True:
                    self._check_live()
                    left = connect_deadline - time.monotonic()
                    if left <= 0:
                        raise TimeoutError("private display connect timed out") from None
                    rlist = [self._stop_fd] if self._stop_fd >= 0 else []
                    readable, writable, _ = select.select(rlist, [self.connection], [], left)
                    if readable:
                        self._check_live()
                    if self.connection in writable:
                        err = self.connection.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                        if err != 0:
                            raise OSError(err, f"private display connect failed: {err}") from None
                        break
            self.manager = None
            self.send(DISPLAY, 1, words(REGISTRY))
            self.sync(MANAGER)
            if self.manager is None:
                raise RuntimeError("private compositor has no virtual pointer manager")
            name = INTERFACE.ljust((len(INTERFACE) + 3) & ~3, b"\0")
            self.send(REGISTRY, 0, words(self.manager, len(INTERFACE)) + name + words(1, MANAGER))
            self.send(MANAGER, 0, words(0, POINTER))
            self.sync()
        except BaseException:
            self.connection.close()
            raise

    def _check_live(self):
        if not self._releasing_button and self._stop_check is not None and self._stop_check():
            raise RuntimeError("pointer cancelled: private desktop stopping")

    def send(self, obj, opcode, args=b""):
        self._check_live()
        payload = memoryview(words(obj, ((8 + len(args)) << 16) | opcode) + args)
        deadline = time.monotonic() + (0.35 if self._releasing_button else 2.0)
        sent = 0
        while sent < len(payload):
            self._check_live()
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private display write timed out")
            rlist = [self._stop_fd] if (not self._releasing_button and self._stop_fd >= 0) else []
            readable, writable, _ = select.select(rlist, [self.connection], [], left)
            if readable:
                self._check_live()
            if not writable:
                raise TimeoutError("private display write timed out")
            try:
                n = self.connection.send(payload[sent:])
            except BlockingIOError:
                continue
            if n <= 0:
                raise ConnectionError("private display disconnected")
            sent += n

    def receive(self, size, *, deadline=None):
        eff_deadline = (
            time.monotonic() + (0.35 if self._releasing_button else 2.0)
            if deadline is None
            else deadline
        )
        data = bytearray()
        while len(data) < size:
            self._check_live()
            left = eff_deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("private display read timed out")
            rlist = [self.connection]
            if not self._releasing_button and self._stop_fd >= 0:
                rlist.append(self._stop_fd)
            readable, _, _ = select.select(rlist, [], [], left)
            self._check_live()
            if self.connection not in readable:
                if not readable:
                    raise TimeoutError("private display read timed out")
                continue
            try:
                chunk = self.connection.recv(size - len(data))
            except BlockingIOError:
                continue
            if not chunk:
                raise ConnectionError("private display disconnected")
            data.extend(chunk)
        return data

    def sync(self, callback=SYNC):
        deadline = time.monotonic() + (0.35 if self._releasing_button else 2.0)
        self.send(DISPLAY, 0, words(callback))
        while True:
            obj, header = struct.unpack("=II", self.receive(8, deadline=deadline))
            opcode, size = header & 0xFFFF, header >> 16
            if size < 8 or size % 4:
                raise ConnectionError("invalid Wayland event size")
            body = self.receive(size - 8, deadline=deadline)
            if obj == DISPLAY and opcode == 0:
                raise ConnectionError(f"Wayland protocol error on private display {body!r}")
            if obj == REGISTRY and opcode == 0:
                name, length = struct.unpack_from("=II", body)
                if body[8 : 8 + length] == INTERFACE:
                    self.manager = name
            if obj == DISPLAY and opcode == 1 and body == words(callback):
                return

    def event(self, opcode, *args):
        self.send(POINTER, opcode, words(time.monotonic_ns() // 1_000_000, *args))
        self.send(POINTER, FRAME)
        self.sync()

    def check(self, x, y):
        if not (0 <= x < self.width and 0 <= y < self.height):
            raise ValueError("point outside private desktop")

    def move(self, x, y):
        self._check_live()
        self.check(x, y)
        self.event(MOTION_ABSOLUTE, x, y, self.width, self.height)

    def click(self, x, y, button="left", count="1"):
        self._check_live()
        code = BUTTONS.get(button)
        count = int(count)
        if not code or not 1 <= count <= 3:
            raise ValueError("expected left|middle|right and 1..3 clicks")
        self.move(x, y)
        for _ in range(count):
            self._check_live()
            self.event(BUTTON, code, 1)
            self._releasing_button = True
            try:
                self.event(BUTTON, code, 0)
            finally:
                self._releasing_button = False

    def _sleep_interruptible(self, seconds):
        self._check_live()
        if self._stop_fd >= 0:
            select.select([self._stop_fd], [], [], seconds)
        else:
            time.sleep(seconds)
        self._check_live()

    def drag(self, x, y, end_x, end_y, button="left"):
        self._check_live()
        if button not in BUTTONS:
            raise ValueError("expected left|middle|right")
        self.check(end_x, end_y)
        self.move(x, y)
        self.event(BUTTON, BUTTONS[button], 1)
        try:
            for i in range(1, 17):
                self._sleep_interruptible(0.008)
                self.move(x + (end_x - x) * i // 16, y + (end_y - y) * i // 16)
        finally:
            self._releasing_button = True
            try:
                self.event(BUTTON, BUTTONS[button], 0)
            finally:
                self._releasing_button = False

    def scroll(self, x, y, dx, dy):
        self._check_live()
        if max(abs(dx), abs(dy)) > 100:
            raise ValueError("scroll exceeds 100 detents")
        self.move(x, y)
        for axis, steps in enumerate((dy, dx)):
            if steps:
                self._check_live()
                self.event(AXIS_DISCRETE, axis, steps * 15 * 256, steps)
