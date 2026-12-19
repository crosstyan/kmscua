import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {Scene, monitorFor, parse} from './scene.js';

const PATH = '/io/github/kmscua/Overlay';
const IFACE = 'io.github.kmscua.Overlay';
const XML = `<node>
  <interface name="${IFACE}">
    <method name="Update">
      <arg name="line" type="s" direction="in"/>
      <arg name="result" type="s" direction="out"/>
    </method>
    <signal name="Control"><arg name="action" type="s"/></signal>
  </interface>
</node>`;

function currentMonitor(m) {
    const manager = global.backend.get_monitor_manager();
    const layout = Main.layoutManager;
    return monitorFor(m, connector =>
        layout.monitors[manager.get_monitor_for_connector(connector)], layout.primaryMonitor);
}

function locked() {
    return Main.sessionMode.isLocked || Main.sessionMode.isGreeter;
}

export default class KmscuaOverlay extends Extension {
    enable() {
        this._object = Gio.DBusExportedObject.wrapJSObject(XML, this);
        this._object.export(Gio.DBus.session, PATH);
        this._layoutId = Main.layoutManager.connect('monitors-changed', () => this._stop());
        this._sessionId = Main.sessionMode.connect('updated', () => {
            if (locked())
                this._stop();
        });
    }

    disable() {
        Main.layoutManager.disconnect(this._layoutId);
        Main.sessionMode.disconnect(this._sessionId);
        this._stop();
        this._object.unexport();
        this._object = null;
    }

    UpdateAsync([line], invocation) {
        const sender = invocation.get_sender();
        try {
            if (locked() || (this._owner && sender !== this._owner))
                throw new Error('Unavailable');
            const m = parse(line);
            if (!this._owner) {
                const monitor = currentMonitor(m);
                this._owner = sender;
                this._watch = Gio.bus_watch_name_on_connection(
                    Gio.DBus.session, sender, Gio.BusNameWatcherFlags.NONE, null,
                    () => {
                        if (this._owner === sender)
                            this._close();
                    });
                this._show(monitor, new Scene(m));
                invocation.return_value(new GLib.Variant('(s)', ['ready']));
                return;
            }
            this._scene.update(m);
            if (m.type === 'status') {
                this._status.text = this._scene.status;
                this._toggle.label = this._scene.paused ? 'Resume' : 'Pause';
            } else {
                this._canvas?.queue_repaint();
            }
            invocation.return_value(new GLib.Variant('(s)', ['ok']));
        } catch {
            if (this._owner === sender)
                this._close();
            invocation.return_dbus_error(`${IFACE}.Rejected`,
                'Overlay busy, locked, unavailable or invalid update');
        }
    }

    _show(monitor, scene) {
        this._scene = scene;
        const {x, y, width, height} = monitor;
        if (!scene.controlsOnly) {
            this._canvas = new St.DrawingArea({
                x, y, width, height, reactive: false, can_focus: false,
            });
            this._canvas.connect('repaint', area => {
                const cr = area.get_context();
                try {
                    scene.paint(cr, ...area.get_surface_size());
                } finally {
                    cr.$dispose();
                }
            });
            Main.layoutManager.addTopChrome(this._canvas);
        }

        // Keep the complete bar inside the controller's top 12% mask,
        // including at fractional scales. Stay clear of the GNOME panel.
        const w = Math.min(width - 16, 530);
        const h = Math.min(Math.floor(height * 0.10), 44);
        const top = Math.min(Math.floor(height * 0.11) - h, 36);
        this._bar = new St.BoxLayout({
            x: x + Math.floor((width - w) / 2), y: y + top, width: w, height: h,
            reactive: false, clip_to_allocation: true,
            style: 'background-color: #132336; color: white; border-radius: 10px; padding: 3px 6px; spacing: 6px; font-size: 13px;',
        });
        const badge = new St.Label({
            text: 'kmscua', y_align: Clutter.ActorAlign.CENTER,
            style: 'color: #56f4d1; font-weight: bold;',
        });
        this._status = new St.Label({text: scene.status, x_expand: true, y_align: Clutter.ActorAlign.CENTER});
        this._status.clutter_text.set_single_line_mode(true);
        this._status.clutter_text.set_ellipsize(Pango.EllipsizeMode.END);
        const button = (label, color, onClick) => {
            const b = new St.Button({
                label, can_focus: false, reactive: true, track_hover: true,
                style: `background-color: ${color}; color: white; padding: 0 10px; border-radius: 7px; font-weight: bold;`,
            });
            b.connect('clicked', onClick);
            return b;
        };
        this._toggle = button('Pause', '#385978', () =>
            this._control(this._scene.paused ? 'resume' : 'pause'));
        const stop = button('Stop', '#b12b42', () => this._stop());
        for (const actor of [badge, this._status, this._toggle, stop])
            this._bar.add_child(actor);
        Main.layoutManager.addTopChrome(this._bar);
    }

    _control(action) {
        if (this._owner) {
            Gio.DBus.session.emit_signal(this._owner, PATH, IFACE, 'Control',
                new GLib.Variant('(s)', [action]));
        }
    }

    _stop() {
        try {
            this._control('stop');
        } finally {
            this._close();
        }
    }

    _close() {
        if (this._watch)
            Gio.bus_unwatch_name(this._watch);
        this._watch = 0;
        this._owner = null;
        this._canvas?.destroy();
        this._bar?.destroy();
        this._canvas = this._bar = null;
        this._scene = this._status = this._toggle = null;
    }
}
