// Validate inside the Shell process too. Any local session-bus peer can
// attempt to call the endpoint without going through the stdin bridge.
import Cairo from 'cairo';
import Pango from 'gi://Pango';
import PangoCairo from 'gi://PangoCairo';

function check(ok) {
    if (!ok)
        throw new Error('Invalid overlay update');
}

function plain(text, limit) {
    check(typeof text === 'string' && text.length <= limit && text.isWellFormed());
    // No Pango markup, control characters or bidi override characters.
    return text.replace(/[\x00-\x1f\x7f-\x9f\u2028-\u202e\u2066-\u2069]/g, ' ').trim();
}

export function parse(line) {
    check(typeof line === 'string' && line.length <= 16384);
    const m = JSON.parse(line);
    check(m && typeof m.type === 'string');
    return m;
}

export function monitorFor(m, lookup, primary) {
    check(m.type === 'monitor');
    check(typeof m.connector === 'string' && /^[a-zA-Z0-9_.-]{1,80}$/.test(m.connector));
    check([m.width, m.height].every(n => Number.isInteger(n) && n > 0 && n <= 16384));
    check(m.controls_only === undefined || typeof m.controls_only === 'boolean');
    const monitor = m.connector === 'primary' ? primary :
        lookup(m.connector) ?? lookup(m.connector.replace(/^HDMI-[AB]-/, 'HDMI-'));
    // Allow video encoder rounding. A rotated or cropped frame cannot
    // safely be mapped by a pair of scale factors.
    check(monitor && monitor.width >= 320 && monitor.height >= 360);
    check(Math.abs((monitor.width * m.height) / (monitor.height * m.width) - 1) < 0.02);
    return monitor;
}

export class Scene {
    constructor(m) {
        this.width = m.width;
        this.height = m.height;
        this.controlsOnly = m.controls_only ?? false;
        this.shapes = new Map();
        this.status = 'Connected';
        this.paused = false;
    }

    update(m) {
        if (m.type === 'status') {
            const text = plain(m.text, 160);
            check(typeof m.paused === 'boolean');
            this.status = text;
            this.paused = m.paused;
            return;
        }
        const {id, x, y, width, height} = m;
        if (id !== undefined)
            check(typeof id === 'string' && id.length > 0 && id.length <= 256);
        if (m.type === 'clear') {
            if (id === undefined)
                this.shapes.clear();
            else
                this.shapes.delete(id);
            return;
        }
        check(!this.controlsOnly);
        const point = (a, b) => check(Number.isFinite(a) && Number.isFinite(b) &&
            a >= 0 && b >= 0 && a <= this.width && b <= this.height);
        const key = id ?? Symbol();
        switch (m.type) {
        case 'label':
            m.text = plain(m.text, 2048);
            if (x === undefined && y === undefined) {
                // Replace the running subtitle even when its ID changes.
                for (const [k, shape] of this.shapes) {
                    if (shape.type === 'label' && shape.x === undefined)
                        this.shapes.delete(k);
                }
            } else {
                point(x, y);
            }
            break;
        case 'rect':
            point(x, y);
            check(Number.isFinite(width) && width > 0 && Number.isFinite(height) && height > 0);
            point(x + width, y + height);
            break;
        case 'arrow':
            point(x, y);
            point(m.end_x, m.end_y);
            break;
        case 'ink':
            check(Array.isArray(m.points) && m.points.length >= 2 && m.points.length <= 512);
            for (const p of m.points) {
                check(Array.isArray(p) && p.length === 2);
                point(p[0], p[1]);
            }
            break;
        default:
            throw new Error('Unknown overlay update');
        }
        if (this.shapes.size >= 64 && !this.shapes.has(key))
            this.shapes.delete(this.shapes.keys().next().value);
        this.shapes.set(key, m);
    }

    paint(cr, w, h) {
        cr.setOperator(Cairo.Operator.CLEAR);
        cr.paint();
        cr.setOperator(Cairo.Operator.OVER);
        cr.setLineCap(Cairo.LineCap.ROUND);
        cr.setLineJoin(Cairo.LineJoin.ROUND);
        const sx = w / this.width;
        const sy = h / this.height;
        for (const m of this.shapes.values()) {
            if (m.type === 'label') {
                drawText(cr, m.text, m.x * sx, m.y * sy, w, h);
                continue;
            }
            if (m.type === 'rect') {
                cr.rectangle(m.x * sx, m.y * sy, m.width * sx, m.height * sy);
            } else if (m.type === 'arrow') {
                const x = m.end_x * sx;
                const y = m.end_y * sy;
                cr.moveTo(m.x * sx, m.y * sy);
                cr.lineTo(x, y);
                const angle = Math.atan2(y - m.y * sy, x - m.x * sx);
                for (const a of [angle + 0.52, angle - 0.52]) {
                    cr.moveTo(x, y);
                    cr.lineTo(x - 16 * Math.cos(a), y - 16 * Math.sin(a));
                }
            } else {
                cr.moveTo(m.points[0][0] * sx, m.points[0][1] * sy);
                for (const [x, y] of m.points)
                    cr.lineTo(x * sx, y * sy);
            }
            cr.setSourceRGBA(0.04, 0.08, 0.12, 0.9);
            cr.setLineWidth(6);
            cr.strokePreserve();
            cr.setSourceRGB(0.2, 0.96, 0.86);
            cr.setLineWidth(3);
            cr.stroke();
        }
    }
}

function drawText(cr, text, x, y, w, h) {
    const layout = PangoCairo.create_layout(cr);
    layout.set_font_description(Pango.FontDescription.from_string('Sans Bold 16px'));
    layout.set_text(text, -1);
    layout.set_width(Math.min(640, w - 48) * Pango.SCALE);
    layout.set_wrap(Pango.WrapMode.WORD_CHAR);
    layout.set_height(-4);
    layout.set_ellipsize(Pango.EllipsizeMode.END);
    const [tw, th] = layout.get_pixel_size();
    if (!Number.isFinite(x)) {
        x = (w - tw) / 2;
        y = h - th - 42;
    }
    x = Math.max(14, Math.min(x, w - tw - 14));
    y = Math.max(12, Math.min(y, h - th - 12));
    cr.setSourceRGBA(0.04, 0.08, 0.12, 0.93);
    cr.rectangle(x - 10, y - 7, tw + 20, th + 14);
    cr.fill();
    cr.setSourceRGB(1, 1, 1);
    cr.moveTo(x, y);
    PangoCairo.show_layout(cr, layout);
}
