"""One persistent virtual pointer on Sway's headless seat.

Small wire client for wlr-virtual-pointer-unstable-v1 (version 1). The
manager and pointer emit no events, and this client receives no file
descriptors. Keeping it alive matters: a headless seat without pointer
capabilities makes GTK ignore Sway IPC's simulated mouse events.
"""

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
    def __init__(self, display, width, height):
        self.width, self.height = width, height
        self.connection = socket.socket(socket.AF_UNIX)
        self.connection.settimeout(2)
        self.connection.connect(display)
        self.manager = None
        self.send(DISPLAY, 1, words(REGISTRY))  # wl_display.get_registry
        # Allocate consecutive Wayland object ids. Reuse this temporary
        # callback id for the manager after wl_display.delete_id.
        self.sync(MANAGER)
        if self.manager is None:
            raise RuntimeError("private compositor has no virtual pointer manager")
        name = INTERFACE.ljust((len(INTERFACE) + 3) & ~3, b"\0")
        self.send(REGISTRY, 0, words(self.manager, len(INTERFACE)) + name + words(1, MANAGER))
        self.send(MANAGER, 0, words(0, POINTER))  # default seat
        self.sync()

    def send(self, obj, opcode, args=b""):
        header = words(obj, ((8 + len(args)) << 16) | opcode)
        self.connection.sendall(header + args)

    def receive(self, size):
        data = bytearray()
        while len(data) < size:
            chunk = self.connection.recv(size - len(data))
            if not chunk:
                raise ConnectionError("private display disconnected")
            data.extend(chunk)
        return data

    def sync(self, callback=SYNC):
        self.send(DISPLAY, 0, words(callback))
        while True:
            obj, header = struct.unpack("=II", self.receive(8))
            opcode, size = header & 0xFFFF, header >> 16
            if size < 8 or size % 4:
                raise ConnectionError("invalid Wayland event size")
            body = self.receive(size - 8)
            if obj == DISPLAY and opcode == 0:
                raise ConnectionError(f"Wayland protocol error on private display {body!r}")
            if obj == REGISTRY and opcode == 0:
                name, length = struct.unpack_from("=II", body)
                if body[8 : 8 + length] == INTERFACE:
                    self.manager = name
            if obj == DISPLAY and opcode == 1 and body == words(callback):
                return  # wl_display.delete_id after wl_callback.done

    def event(self, opcode, *args):
        self.send(POINTER, opcode, words(time.monotonic_ns() // 1_000_000, *args))
        self.send(POINTER, FRAME)
        self.sync()

    def check(self, x, y):
        if not (0 <= x < self.width and 0 <= y < self.height):
            raise ValueError("point outside private desktop")

    def move(self, x, y):
        self.check(x, y)
        self.event(MOTION_ABSOLUTE, x, y, self.width, self.height)

    def click(self, x, y, button="left", count="1"):
        code = BUTTONS.get(button)
        count = int(count)
        if not code or not 1 <= count <= 3:
            raise ValueError("expected left|middle|right and 1..3 clicks")
        self.move(x, y)
        for _ in range(count):
            self.event(BUTTON, code, 1)
            self.event(BUTTON, code, 0)

    def drag(self, x, y, end_x, end_y, button="left"):
        if button not in BUTTONS:
            raise ValueError("expected left|middle|right")
        self.check(end_x, end_y)
        self.move(x, y)
        self.event(BUTTON, BUTTONS[button], 1)
        try:
            for i in range(1, 17):
                time.sleep(0.008)
                self.move(x + (end_x - x) * i // 16, y + (end_y - y) * i // 16)
        finally:
            self.event(BUTTON, BUTTONS[button], 0)

    def scroll(self, x, y, dx, dy):
        if max(abs(dx), abs(dy)) > 100:
            raise ValueError("scroll exceeds 100 detents")
        self.move(x, y)
        for axis, steps in enumerate((dy, dx)):
            if steps:
                self.event(AXIS_DISCRETE, axis, steps * 15 * 256, steps)
