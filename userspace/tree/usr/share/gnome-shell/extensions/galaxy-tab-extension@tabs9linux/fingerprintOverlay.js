// SPDX-License-Identifier: MIT
//
// Under-display fingerprint target, merged into the shell extension so it is
// also present on the lock screen and in the GDM greeter.  It holds no
// authentication state: it reads the driver's short-lived leases, tells the
// root broker that a visible target is available, and acknowledges a light
// request only after the drawn frame has been presented.  The target is a
// plain white ring, filled while the finger is down, with no text or backing;
// a press outside it cancels the pending verification without blocking the
// session UI.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';
import Clutter from 'gi://Clutter';
import cairo from 'cairo';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as Config from 'resource:///org/gnome/shell/misc/config.js';

const ACTIVE_LEASE = '/run/gts9wifi-fingerprint/active';
const LIGHT_REQUEST = '/run/gts9wifi-fingerprint/light';
const BUS_NAME = 'io.github.lymeeee.Gts9wifiFingerprintUI';
const OBJECT_PATH = '/io/github/lymeeee/Gts9wifiFingerprintUI';
const INTERFACE = BUS_NAME;

const RAW_WIDTH = 1600;
const RAW_HEIGHT = 2560;
// The FOD rect is reported in the portrait touch coordinate space.  This is
// the X710 centre the kernel accepts; the driver writes the same rect.
const DEFAULT_FOD_RECT = [700, 2250, 960, 2480];
// 14.8 mm optical target on the 147.7 mm short side of the X710 panel.
const SENSOR_DIAMETER_RATIO = 14.8 / 147.7;
const RING_WIDTH = 2.5;
// A slightly padded hit zone keeps a near-miss from cancelling verification.
const HIT_PADDING = 16;
const BACKLIGHT_DIR = '/sys/class/backlight/ae94000.dsi.0';
const NORMAL_MAX_NITS = 420;
const DEFAULT_FOD_NITS = 750;
// Cap dimmed background luminance well below 200 nit during HBM capture so
// pressing the sensor never flashes the surrounding screen.
const DIM_TARGET_MAX_NITS = 140;
const DIM_ALPHA_MIN = 0.60;
const DIM_ALPHA_MAX = 0.92;
// GNOME 50 removed the X11-only input-region chrome option; non-reactive
// actors stay input-transparent without it.
function topChromeOptions(trackFullscreen) {
    const options = {trackFullscreen};
    if (Number.parseInt(Config.PACKAGE_VERSION, 10) < 50)
        options.affectsInputRegion = false;
    return options;
}

const TRANSFORM_POINTS = [
    (u, v) => [u, v],
    (u, v) => [1 - v, u],
    (u, v) => [1 - u, 1 - v],
    (u, v) => [v, 1 - u],
    (u, v) => [1 - u, v],
    (u, v) => [v, u],
    (u, v) => [u, 1 - v],
    (u, v) => [1 - v, 1 - u],
];

function readText(path) {
    try {
        const [, bytes] = GLib.file_get_contents(path);
        return new TextDecoder().decode(bytes);
    } catch {
        return '';
    }
}

function readInt(path, fallback) {
    const parsed = Number.parseInt(readText(path).trim(), 10);
    return Number.isFinite(parsed) ? parsed : fallback;
}

function fodNitsFromDbv(dbv) {
    if (!Number.isFinite(dbv) || dbv < 1282)
        return DEFAULT_FOD_NITS;
    if (dbv <= 1623)
        return 420 + ((dbv - 1282) * (634 - 420)) / (1623 - 1282);
    return 634 + ((Math.min(dbv, 2047) - 1623) * (900 - 634)) / (2047 - 1623);
}

// Compute the gamma-corrected black overlay alpha needed to keep the non-FOD
// screen area at min(userNits, DIM_TARGET_MAX_NITS) while the panel is in HBM.
function computeHbmDimAlpha() {
    const raw = readInt(`${BACKLIGHT_DIR}/brightness`, 1024);
    const maxRaw = Math.max(1, readInt(`${BACKLIGHT_DIR}/max_brightness`, 2047));
    const frac = Math.max(0, Math.min(1, raw / maxRaw));
    const userNits = Math.max(2, NORMAL_MAX_NITS * Math.pow(frac, 1.7));
    const fodNits = fodNitsFromDbv(readInt(`${BACKLIGHT_DIR}/fod_brightness`, 1808));
    const targetNits = Math.min(userNits, DIM_TARGET_MAX_NITS);
    const linearRatio = Math.max(0.004, Math.min(0.25, targetNits / fodNits));
    const alpha = 1 - Math.pow(linearRatio, 1 / 2.2);
    return Math.max(DIM_ALPHA_MIN, Math.min(DIM_ALPHA_MAX, alpha));
}

function drawFingerprintGlyph(cr, cx, cy, scale) {
    cr.save();
    cr.translate(cx, cy);
    cr.setLineCap(cairo.LineCap.ROUND);
    cr.setLineWidth(Math.max(2, scale * 0.11));
    cr.setSourceRGBA(1, 1, 1, 0.92);

    // Outer ridge arcs (classic One UI minimalist fingerprint ridges).
    cr.newPath();
    cr.arc(0, scale * 0.08, scale * 0.95, -Math.PI * 0.84, -Math.PI * 0.16);
    cr.stroke();

    cr.newPath();
    cr.arc(0, scale * 0.12, scale * 0.72, -Math.PI * 0.92, -Math.PI * 0.08);
    cr.stroke();

    cr.newPath();
    cr.arc(0, scale * 0.14, scale * 0.72, Math.PI * 0.14, Math.PI * 0.44);
    cr.stroke();

    cr.newPath();
    cr.arc(0, scale * 0.14, scale * 0.72, Math.PI * 0.58, Math.PI * 0.86);
    cr.stroke();

    // Middle ridge loop.
    cr.newPath();
    cr.arc(0, scale * 0.16, scale * 0.48, -Math.PI * 0.95, Math.PI * 0.30);
    cr.stroke();

    cr.newPath();
    cr.arc(0, scale * 0.16, scale * 0.48, Math.PI * 0.52, Math.PI * 0.88);
    cr.stroke();

    // Inner core ridge.
    cr.newPath();
    cr.arc(0, scale * 0.18, scale * 0.24, -Math.PI * 0.95, Math.PI * 0.42);
    cr.stroke();

    cr.newPath();
    cr.moveTo(0, scale * 0.16);
    cr.lineTo(0, scale * 0.54);
    cr.stroke();

    cr.restore();
}

function parseActiveLease(contents, now) {
    const match = /^active ([0-9]+)(?: [a-z]+)?\n?$/.exec(contents ?? '');
    if (!match)
        return false;
    const expires = Number(match[1]);
    return Number.isSafeInteger(expires) && expires > now &&
        expires - now <= 3_100_000;
}

function parseLightRequest(contents, now) {
    const match = /^prepare ([0-9]+)\n?$/.exec(contents ?? '');
    const token = match ? Number(match[1]) : 0;
    return Number.isSafeInteger(token) && token > 0 && token <= now &&
        now - token < 1_000_000 ? token : 0;
}

function parseFodRect(contents) {
    const values = (contents ?? '').split(/\s+/).filter(field => field !== '');
    if (values.length !== 4)
        return null;
    const rect = values.map(value => Number(value));
    if (!rect.every(Number.isInteger) || rect[2] <= rect[0] || rect[3] <= rect[1])
        return null;
    return rect;
}

function findFodRect() {
    const directory = Gio.File.new_for_path('/sys/bus/i2c/devices');
    let enumerator = null;
    try {
        enumerator = directory.enumerate_children('standard::name',
            Gio.FileQueryInfoFlags.NONE, null);
        for (let info = enumerator.next_file(null); info; info = enumerator.next_file(null)) {
            const name = info.get_name();
            const entry = `/sys/bus/i2c/devices/${name}`;
            if (readText(`${entry}/name`).trim().toLowerCase() !== 'fts1ba90a')
                continue;
            const rect = parseFodRect(readText(`${entry}/fod_rect`));
            if (rect)
                return rect;
        }
    } catch {
        // The sensor is not ready yet; fall back to the X710 rect.
    } finally {
        enumerator?.close(null);
    }
    return DEFAULT_FOD_RECT;
}

function sensorFractions(rect, transform) {
    const [left, top, right, bottom] = rect;
    // The DTS applies touchscreen-swapped-x-y and touchscreen-inverted-x:
    // landscape x = raw y, landscape y = RAW_WIDTH - 1 - raw x.  Transform 0
    // is that native landscape panel; Mutter's rotation is applied after it.
    const u = ((top + bottom) / 2) / RAW_HEIGHT;
    const v = 1 - ((left + right) / 2) / RAW_WIDTH;
    return TRANSFORM_POINTS[transform & 7](u, v);
}

function sensorGeometry(rect, transform, width, height) {
    const [u, v] = sensorFractions(rect, transform);
    const diameter = Math.round(Math.min(width, height) * SENSOR_DIAMETER_RATIO);
    return {cx: u * width, cy: v * height, radius: diameter / 2};
}

export class FingerprintOverlay {
    constructor() {
        this._container = null;
        this._area = null;
        this._target = null;
        this._monitor = null;
        this._rect = DEFAULT_FOD_RECT;
        this._transform = 0;
        this._active = false;
        this._pressed = false;
        this._dismissed = false;
        this._lightToken = 0;
        this._presentedToken = 0;
        this._presentingToken = 0;
        this._presentPaints = 0;
        this._paintId = 0;
        this._presentTimeoutId = 0;
        this._tickId = 0;
        this._nextPulse = 0;
        this._sessionId = null;
        this._sessionLookup = false;
        this._pulsePending = null;
        this._brokerErrorLogged = false;
        this._monitorsId = 0;
        this._sessionModeId = 0;
        this._capturedId = 0;
    }

    enable() {
        this._area = new St.DrawingArea({reactive: false});
        this._area.connect('repaint', actor => this._draw(actor));

        // The actor spans the monitor but stays input-transparent: the lock
        // screen and GDM already hold a modal grab, so presses are observed
        // through a stage capture handler instead of an actor grab.
        this._container = new St.Widget({reactive: false, visible: false});
        this._container.add_child(this._area);
        Main.layoutManager.addTopChrome(this._container, topChromeOptions(false));

        this._monitorsId = Main.layoutManager.connect('monitors-changed', () => {
            this._refreshGeometry();
            this._layout();
            this._area.queue_repaint();
        });
        this._sessionModeId = Main.sessionMode.connect('updated', () => {
            this._sessionId = null;
            this._layout();
            this._raise();
        });

        this._refreshGeometry();
        this._layout();
        this._tickId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            this._tick();
            return GLib.SOURCE_CONTINUE;
        });
    }

    disable() {
        if (this._tickId) {
            GLib.source_remove(this._tickId);
            this._tickId = 0;
        }
        this._cancelPresentation();
        this._setCapture(false);
        if (this._monitorsId) {
            Main.layoutManager.disconnect(this._monitorsId);
            this._monitorsId = 0;
        }
        if (this._sessionModeId) {
            Main.sessionMode.disconnect(this._sessionModeId);
            this._sessionModeId = 0;
        }
        if (this._container) {
            Main.layoutManager.removeChrome(this._container);
            this._container.destroy();
            this._container = null;
        }
        this._area = null;
    }

    _refreshGeometry() {
        this._rect = findFodRect();
        this._queryTransform();
    }

    _queryTransform() {
        Gio.DBus.session.call(
            'org.gnome.Mutter.DisplayConfig',
            '/org/gnome/Mutter/DisplayConfig',
            'org.gnome.Mutter.DisplayConfig',
            'GetCurrentState',
            null, null, Gio.DBusCallFlags.NONE, 1000, null,
            (connection, result) => {
                try {
                    const reply = connection.call_finish(result);
                    const [, , logicalMonitors] = reply.deep_unpack();
                    for (const monitor of logicalMonitors) {
                        const specs = monitor[5];
                        if (!specs.some(spec => spec[0] === 'DSI-1'))
                            continue;
                        this._transform = Number(monitor[3]) & 7;
                        this._layout();
                        this._area?.queue_repaint();
                        return;
                    }
                } catch {
                    // Keep the previous transform; geometry falls back to 0.
                }
            });
    }

    _layout() {
        const monitor = Main.layoutManager.primaryMonitor;
        if (!monitor || !this._container)
            return;
        this._monitor = monitor;
        this._container.set_position(monitor.x, monitor.y);
        this._container.set_size(monitor.width, monitor.height);
        this._area.set_position(0, 0);
        this._area.set_size(monitor.width, monitor.height);
        const {cx, cy, radius} = sensorGeometry(
            this._rect, this._transform, monitor.width, monitor.height);
        this._target = {
            cx,
            cy,
            hitRadius: radius + RING_WIDTH / 2 + HIT_PADDING,
        };
        this._area.queue_repaint();
    }

    _tick() {
        const now = GLib.get_monotonic_time();
        if (!parseActiveLease(readText(ACTIVE_LEASE), now)) {
            this._dismissed = false;
            if (this._active)
                this._finishHide();
            return;
        }

        this._active = true;
        if (this._dismissed)
            return;
        if (!this._container.visible)
            this._show(now);
        else
            this._raise();
        if (now >= this._nextPulse) {
            this._pulse(true);
            this._nextPulse = now + 250_000;
        }

        const token = parseLightRequest(readText(LIGHT_REQUEST), now);
        if (token !== this._lightToken) {
            this._lightToken = token;
            this._pressed = token > 0;
            this._presentedToken = 0;
            this._area.queue_repaint();
            if (token)
                this._schedulePresentation(token);
            else
                this._cancelPresentation();
        }
    }

    _show(now) {
        this._layout();
        this._container.show();
        this._raise();
        this._setCapture(true);
        this._pressed = false;
        this._area.queue_repaint();
        this._pulse(true);
        this._nextPulse = now + 250_000;
    }

    _finishHide() {
        this._cancelPresentation();
        this._setCapture(false);
        this._active = false;
        this._pressed = false;
        this._lightToken = 0;
        this._presentedToken = 0;
        this._container.hide();
        this._pulse(false);
    }

    _dismiss() {
        if (!this._active)
            return;
        if (this._sessionId)
            this._callBroker('Cancel', new GLib.Variant('(s)', [this._sessionId]));
        this._dismissed = true;
        this._setCapture(false);
        this._container.hide();
        this._cancelPresentation();
    }

    // The lock screen's lightbox and the GDM dialog are raised to the top of
    // uiGroup, above our top chrome; keep the target above them so the card
    // is not dimmed into the dark shade.  The shield raises its lightbox
    // during the fade, so re-check while the target is up.
    _raise() {
        if (!this._container?.visible || Main.sessionMode.currentMode === 'user')
            return;
        if (Main.uiGroup.get_last_child() !== this._container)
            Main.uiGroup.set_child_above_sibling(this._container, null);
    }

    _setCapture(active) {
        if (active && !this._capturedId) {
            this._capturedId = global.stage.connect('captured-event',
                (actor, event) => this._onCapturedEvent(event));
        } else if (!active && this._capturedId) {
            global.stage.disconnect(this._capturedId);
            this._capturedId = 0;
        }
    }

    _onCapturedEvent(event) {
        if (!this._active || this._dismissed || !this._container?.visible)
            return Clutter.EVENT_PROPAGATE;
        const type = event.type();
        if (type !== Clutter.EventType.BUTTON_PRESS &&
            type !== Clutter.EventType.TOUCH_BEGIN)
            return Clutter.EVENT_PROPAGATE;
        const target = this._target;
        if (!target)
            return Clutter.EVENT_PROPAGATE;
        const [x, y] = event.get_coords();
        if (!Number.isFinite(x) || !Number.isFinite(y))
            return Clutter.EVENT_PROPAGATE;
        const monitor = this._monitor;
        const localX = x - (monitor?.x ?? 0);
        const localY = y - (monitor?.y ?? 0);
        const distance = Math.hypot(localX - target.cx, localY - target.cy);
        if (distance > target.hitRadius)
            this._dismiss();
        return Clutter.EVENT_PROPAGATE;
    }

    _draw(area) {
        const cr = area.get_context();
        const [width, height] = area.get_surface_size();
        cr.setOperator(cairo.Operator.SOURCE);
        if (this._active && this._pressed) {
            const {cx, cy, radius} = sensorGeometry(
                this._rect, this._transform, width, height);
            const dimAlpha = computeHbmDimAlpha();

            // 1. Dim the surrounding screen so HBM never flashes the user.
            cr.setSourceRGBA(0, 0, 0, dimAlpha);
            cr.paint();

            // 2. Soft One UI-style cool glow halo outside the optical aperture.
            cr.setOperator(cairo.Operator.OVER);
            const halo = new cairo.RadialGradient(
                cx, cy, radius * 0.96, cx, cy, radius * 1.55);
            halo.addColorStopRGBA(0.0, 0.78, 0.93, 1.0, 0.52);
            halo.addColorStopRGBA(0.45, 0.65, 0.86, 1.0, 0.18);
            halo.addColorStopRGBA(1.0, 0.65, 0.86, 1.0, 0.0);
            cr.setSource(halo);
            cr.arc(cx, cy, radius * 1.55, 0, 2 * Math.PI);
            cr.fill();

            // 3. Undimmed pure white illumination circle over the EL721 sensor.
            cr.setOperator(cairo.Operator.SOURCE);
            cr.setSourceRGBA(1, 1, 1, 1);
            cr.arc(cx, cy, radius, 0, 2 * Math.PI);
            cr.fill();
        } else {
            cr.setSourceRGBA(0, 0, 0, 0);
            cr.paint();
            if (this._active) {
                const {cx, cy, radius} = sensorGeometry(
                    this._rect, this._transform, width, height);

                // Subtle dark translucent badge so the target stays legible on
                // both light and dark wallpapers without dimming the screen.
                cr.setOperator(cairo.Operator.OVER);
                cr.setSourceRGBA(0.05, 0.06, 0.08, 0.58);
                cr.arc(cx, cy, radius * 1.08, 0, 2 * Math.PI);
                cr.fill();

                cr.setSourceRGBA(1, 1, 1, 0.36);
                cr.setLineWidth(RING_WIDTH);
                cr.arc(cx, cy, radius * 1.04, 0, 2 * Math.PI);
                cr.stroke();

                drawFingerprintGlyph(cr, cx, cy, radius * 0.56);
            }
        }
        cr.$dispose();
    }

    _schedulePresentation(token) {
        this._cancelPresentation();
        this._presentingToken = token;
        this._presentPaints = 0;
        this._paintId = global.stage.connect('after-paint', () => {
            this._presentPaints++;
            if (this._presentPaints < 2) {
                // Force a second frame so the first paint that counted is not
                // an older commit than the one carrying the shade.
                this._area.queue_repaint();
                return;
            }
            this._disconnectPaint();
            this._presentTimeoutId = GLib.timeout_add(
                GLib.PRIORITY_DEFAULT, 35, () => {
                    this._presentTimeoutId = 0;
                    this._present(token);
                    return GLib.SOURCE_REMOVE;
                });
        });
    }

    _cancelPresentation() {
        this._disconnectPaint();
        if (this._presentTimeoutId) {
            GLib.source_remove(this._presentTimeoutId);
            this._presentTimeoutId = 0;
        }
        this._presentingToken = 0;
    }

    _disconnectPaint() {
        if (this._paintId) {
            global.stage.disconnect(this._paintId);
            this._paintId = 0;
        }
    }

    _present(token) {
        const now = GLib.get_monotonic_time();
        if (token !== this._lightToken || this._presentingToken !== token ||
            !this._active || this._dismissed || !this._container.visible ||
            token === this._presentedToken ||
            parseLightRequest(readText(LIGHT_REQUEST), now) !== token) {
            this._presentingToken = 0;
            return;
        }
        if (this._sessionId)
            this._callBroker('Presented',
                new GLib.Variant('(st)', [this._sessionId, token]));
        this._presentedToken = token;
        this._presentingToken = 0;
    }

    _ensureSession() {
        if (this._sessionId || this._sessionLookup)
            return;
        this._sessionLookup = true;
        Gio.DBus.system.call(
            'org.freedesktop.login1',
            '/org/freedesktop/login1/seat/seat0',
            'org.freedesktop.DBus.Properties',
            'Get',
            new GLib.Variant('(ss)',
                ['org.freedesktop.login1.Seat', 'ActiveSession']),
            new GLib.VariantType('(v)'), Gio.DBusCallFlags.NONE, 1000, null,
            (connection, result) => {
                this._sessionLookup = false;
                try {
                    const reply = connection.call_finish(result);
                    let [active] = reply.deep_unpack();
                    if (active instanceof GLib.Variant)
                        active = active.deep_unpack();
                    const [sessionId, sessionPath] = active;
                    if (sessionId && sessionPath && sessionPath !== '/')
                        this._sessionId = String(sessionId);
                } catch {
                    this._sessionId = null;
                }
                if (this._sessionId && this._pulsePending !== null) {
                    const pending = this._pulsePending;
                    this._pulsePending = null;
                    this._callBroker('Pulse',
                        new GLib.Variant('(sb)', [this._sessionId, pending]));
                }
            });
    }

    _pulse(available) {
        if (!this._sessionId) {
            this._pulsePending = available;
            this._ensureSession();
            return;
        }
        this._pulsePending = null;
        this._callBroker('Pulse',
            new GLib.Variant('(sb)', [this._sessionId, available]));
    }

    _callBroker(method, parameters) {
        Gio.DBus.system.call(
            BUS_NAME, OBJECT_PATH, INTERFACE, method, parameters, null,
            Gio.DBusCallFlags.NONE, 2000, null,
            (connection, result) => {
                try {
                    connection.call_finish(result);
                    this._brokerErrorLogged = false;
                } catch (error) {
                    const message = String(error?.message ?? error);
                    if (message.includes('NotActiveSession')) {
                        this._sessionId = null;
                        if (this._active)
                            this._pulsePending = true;
                    }
                    if (!this._brokerErrorLogged) {
                        console.log(`Galaxy Tab fingerprint ${method}: ${message}`);
                        this._brokerErrorLogged = true;
                    }
                }
            });
    }
}
