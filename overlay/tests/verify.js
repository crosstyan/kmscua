// Loaded only inside the test's private, headless GNOME Shell. Exercise the
// actual St.Button signal handlers without generating input events.
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Overlay from './overlay.js';

export default class TestOverlay extends Overlay {
    _show(monitor, scene) {
        super._show(monitor, scene);
        let expected = 'Running';
        GLib.timeout_add(GLib.PRIORITY_DEFAULT, 80, () => {
            if (scene !== this._scene)
                return GLib.SOURCE_REMOVE;
            if (this._status.text !== expected || !this._bar.mapped)
                return GLib.SOURCE_CONTINUE;
            const bar = this._bar;
            if (bar.y < monitor.y || bar.y + bar.height > monitor.y + monitor.height * 0.12)
                throw new Error('Control bar outside video mask');
            if (scene.controlsOnly !== !this._canvas ||
                this._canvas && (!this._canvas.mapped || this._canvas.reactive ||
                    this._canvas.width !== monitor.width || this._canvas.height !== monitor.height))
                throw new Error('Unexpected canvas');
            const button = expected === 'Stopping' ? bar.get_last_child() : this._toggle;
            const [x, y] = button.get_transformed_position();
            const pick = (a, b) => global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, a, b);
            if (pick(x + button.width / 2, y + button.height / 2) !== button ||
                this._canvas && pick(monitor.x + 80, monitor.y + 140) === this._canvas)
                throw new Error('Unexpected pointer target');
            if (expected === 'Stopping') {
                button.emit('clicked', 1);
                return GLib.SOURCE_REMOVE;
            }
            expected = expected === 'Running' ? 'Paused' : 'Stopping';
            button.emit('clicked', 1);
            return GLib.SOURCE_CONTINUE;
        });
    }
}
