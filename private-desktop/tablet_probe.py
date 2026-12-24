from PyQt6.QtCore import QEvent
from PyQt6.QtWidgets import QApplication, QWidget


class Canvas(QWidget):
    def tabletEvent(self, event):
        pos = event.position().toPoint()
        sample = (pos.x(), pos.y(), round(event.pressure(), 2), round(event.xTilt()), round(event.yTilt()))
        if event.type() == QEvent.Type.TabletPress:
            self.start = sample
            self.peak = 0.0
        if event.type() == QEvent.Type.TabletRelease:
            self.setWindowTitle(f"{event.pointerType().name} {self.start} {self.peak} {sample}")
        elif event.pressure() > 0:
            self.peak = max(self.peak, sample[2])
        event.accept()


app = QApplication([])
canvas = Canvas()
canvas.setWindowTitle("Tablet probe")
canvas.show()
app.exec()
