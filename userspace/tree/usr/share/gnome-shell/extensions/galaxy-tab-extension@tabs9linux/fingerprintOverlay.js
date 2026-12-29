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

const RUN_DIR = '/run/gts9wifi-fingerprint';
const ACTIVE_LEASE = `${RUN_DIR}/active`;
const LIGHT_REQUEST = `${RUN_DIR}/light`;
const LIGHT_RELEASE = `${RUN_DIR}/last-release`;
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
const DEFAULT_FOD_NITS = 900;
// Match the user's current SDR luminance while the panel is in FOD HBM.
const DIM_TARGET_MAX_NITS = NORMAL_MAX_NITS;
const DIM_ALPHA_MIN = 0.22;
const DIM_ALPHA_MAX = 0.92;
// In HDR (EDR) mode Mutter already attenuates desktop content for 900 nit HBM,
// so FOD needs no dimming veil at all.
const DIM_ALPHA_HDR = 0;
const TICK_IDLE_MS = 50;
const TICK_ACTIVE_MS = 16;
const HBM_EXIT_POLL_MS = 4;
const HBM_EXIT_MAX_WAIT_MS = 120;
const HBM_EXIT_SETTLE_120HZ_MS = 9;
const HBM_EXIT_SETTLE_60HZ_MS = 17;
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
// screen area matching the user's current luminance while the panel is in HBM.
function computeHbmDimAlpha(hdrActive) {
    if (hdrActive || readInt(`${BACKLIGHT_DIR}/hbm_nits`, 0) > 0)
        return DIM_ALPHA_HDR;
    const kernelNits = readInt(`${BACKLIGHT_DIR}/current_nits`, -1);
    let userNits;
    if (kernelNits > 0) {
        userNits = Math.max(2, Math.min(NORMAL_MAX_NITS, kernelNits));
    } else {
        const raw = readInt(`${BACKLIGHT_DIR}/brightness`, 1024);
        const maxRaw = Math.max(1, readInt(`${BACKLIGHT_DIR}/max_brightness`, 2047));
        const frac = Math.max(0, Math.min(1, raw / maxRaw));
        userNits = Math.max(2, NORMAL_MAX_NITS * Math.pow(frac, 1.7));
    }
    const fodNits = fodNitsFromDbv(readInt(`${BACKLIGHT_DIR}/fod_brightness`, 1808));
    const targetNits = Math.min(userNits, DIM_TARGET_MAX_NITS);
    const linearRatio = Math.max(0.004, Math.min(0.60, targetNits / fodNits));
    const alpha = 1 - Math.pow(linearRatio, 1 / 2.2);
    return Math.max(DIM_ALPHA_MIN, Math.min(DIM_ALPHA_MAX, alpha));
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

function parseLightRelease(contents, now) {
    const match = /^release ([0-9]+)\n?$/.exec(contents ?? '');
    const ts = match ? Number(match[1]) : 0;
    return Number.isSafeInteger(ts) && ts > 0 && ts <= now &&
        now - ts < 1_000_000 ? ts : 0;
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
        this._dimLayer = null;
        this._area = null;
        this._aperture = null;
        this._peakColorState = null;
        this._icon = null;
        this._target = null;
        this._monitor = null;
        this._dsiOrigin = null;
        this._dsiConnectorKnown = false;
        this._dsiConnectorActive = true;
        this._unavailable = false;
        this._rect = DEFAULT_FOD_RECT;
        this._transform = 0;
        this._active = false;
        this._hdrActive = false;
        this._pressed = false;
        this._uiReady = false;
        this._uiReadyPaints = 0;
        this._uiReadyPaintId = 0;
        this._dimActive = false;
        this._dimOutTimerId = 0;
        this._dimFadeGen = 0;
        this._exitingRelease = 0;
        this._dismissed = false;
        this._lightToken = 0;
        this._presentedToken = 0;
        this._presentingToken = 0;
        this._presentPaints = 0;
        this._paintId = 0;
        this._presentTimeoutId = 0;
        this._tickId = 0;
        this._tickIntervalMs = 0;
        this._nextPulse = 0;
        this._sessionId = null;
        this._sessionLookup = false;
        this._pulsePending = null;
        this._cancelPending = false;
        this._swallowButton = 0;
        this._swallowTouchSeq = null;
        this._swallowTimeoutId = 0;
        this._brokerErrorLogged = false;
        this._monitorsId = 0;
        this._sessionModeId = 0;
        this._capturedId = 0;
        this._runMonitor = null;
    }

    enable() {
        this._dimLayer = new St.Widget({
            reactive: false,
            style: 'background-color: #000000;',
            opacity: 0,
        });
        this._area = new St.DrawingArea({reactive: false});
        this._area.connect('repaint', actor => this._draw(actor));
        this._aperture = new St.Widget({
            reactive: false,
            visible: false,
            style: 'background-color: #ffffff;',
        });
        this._peakColorState = this._createPeakColorState();
        this._icon = new St.Icon({
            icon_name: 'auth-fingerprint-symbolic',
            reactive: false,
            style: 'color: #ffffff;',
            visible: false,
        });

        // The actor spans the monitor but stays input-transparent: the lock
        // screen and GDM already hold a modal grab, so presses are observed
        // through a stage capture handler instead of an actor grab.
        // _dimLayer sits behind _area so GPU opacity fades never dim the pure
        // white optical illumination circle (_aperture) over the EL721 sensor.
        this._container = new St.Widget({reactive: false, visible: false});
        this._container.add_child(this._dimLayer);
        this._container.add_child(this._area);
        this._container.add_child(this._aperture);
        this._container.add_child(this._icon);
        Main.layoutManager.addTopChrome(this._container, topChromeOptions(false));

        this._monitorsId = Main.layoutManager.connect('monitors-changed', () => {
            this._refreshGeometry();
            this._layout();
            if (this._active && !this._dismissed && !this._exitingRelease) {
                if (this._monitor) {
                    if (!this._container.visible) {
                        this._show(GLib.get_monotonic_time(), false);
                    } else {
                        this._applySessionDim();
                        this._raise();
                    }
                } else if (!this._unavailable || this._container.visible) {
                    this._markUnavailable();
                }
            }
            this._area.queue_repaint();
        });
        this._sessionModeId = Main.sessionMode.connect('updated', () => {
            this._sessionId = null;
            this._layout();
            this._raise();
        });

        this._refreshGeometry();
        this._layout();
        this._ensureSession();
        this._startRunMonitor();
        this._setTickInterval(TICK_IDLE_MS);
    }

    _startRunMonitor() {
        this._stopRunMonitor();
        try {
            const dir = Gio.File.new_for_path(RUN_DIR);
            this._runMonitor = dir.monitor_directory(
                Gio.FileMonitorFlags.NONE, null);
            this._runMonitor.connect('changed', () => {
                if (this._container)
                    this._tick();
            });
        } catch (error) {
            console.warn(`Galaxy Tab fingerprint dir monitor failed: ${error}`);
            this._runMonitor = null;
        }
    }

    _stopRunMonitor() {
        if (this._runMonitor) {
            this._runMonitor.cancel();
            this._runMonitor = null;
        }
    }

    disable() {
        if (this._tickId) {
            GLib.source_remove(this._tickId);
            this._tickId = 0;
            this._tickIntervalMs = 0;
        }
        this._stopRunMonitor();
        this._cancelDimOut();
        this._cancelUiReady();
        this._dimLayer?.remove_all_transitions();
        this._dimActive = false;
        this._exitingRelease = 0;
        this._active = false;
        this._unavailable = false;
        this._uiReady = false;
        this._cancelPending = false;
        this._clearSwallow();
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
        this._dimLayer = null;
        this._area = null;
        this._aperture = null;
        this._peakColorState = null;
        this._icon = null;
    }

    _createPeakColorState() {
        try {
            const ctx = global.stage.get_context();
            if (ctx && Clutter.ColorStateParams?.new_full) {
                const primaries = Clutter.Colorspace.to_primaries(
                    Clutter.Colorspace.SRGB);
                // High max_lum/ref_lum ratio guarantees luminance_mapping >= 1.0
                // across the entire HDR brightness slider (10..420 nit), keeping
                // the optical FOD circle at full 900 nit peak even in HDR mode.
                return Clutter.ColorStateParams.new_full(
                    ctx,
                    Clutter.Colorspace.SRGB,
                    Clutter.TransferFunction.GAMMA22,
                    primaries,
                    -1.0,
                    0.0005,
                    10000.0,
                    80.0,
                    10000.0);
            }
        } catch (error) {
            console.warn(`Galaxy Tab fingerprint peak color state failed: ${error}`);
        }
        return null;
    }

    _syncAperture() {
        if (!this._aperture)
            return;
        const show = this._active && this._pressed;
        if (show && this._peakColorState && 'color_state' in this._aperture)
            this._aperture.color_state = this._peakColorState;
        this._aperture.visible = show;
    }

    _syncIcon() {
        if (!this._icon)
            return;
        const show = this._active && !this._pressed;
        if (show && this._peakColorState && 'color_state' in this._icon)
            this._icon.color_state = this._peakColorState;
        this._icon.visible = show;
    }

    _setTickInterval(intervalMs) {
        if (this._tickId && this._tickIntervalMs === intervalMs)
            return;
        if (this._tickId)
            GLib.source_remove(this._tickId);
        this._tickIntervalMs = intervalMs;
        this._tickId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, intervalMs, () => {
            this._tick();
            return GLib.SOURCE_CONTINUE;
        });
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
                if (!this._container)
                    return;
                try {
                    const reply = connection.call_finish(result);
                    const [, , logicalMonitors] = reply.deep_unpack();
                    this._dsiConnectorKnown = true;
                    for (const monitor of logicalMonitors) {
                        const specs = monitor[5];
                        if (!specs.some(spec => spec[0] === 'DSI-1'))
                            continue;
                        this._dsiConnectorActive = true;
                        this._dsiOrigin = {
                            x: Number(monitor[0]),
                            y: Number(monitor[1]),
                        };
                        this._transform = Number(monitor[3]) & 7;
                        this._layout();
                        if (this._active && !this._dismissed && !this._exitingRelease) {
                            if (this._monitor) {
                                if (!this._container.visible)
                                    this._show(GLib.get_monotonic_time(), false);
                                else
                                    this._raise();
                            }
                        }
                        this._area?.queue_repaint();
                        return;
                    }
                    this._dsiConnectorActive = false;
                    this._dsiOrigin = null;
                    this._layout();
                    if (this._active && !this._monitor &&
                        (!this._unavailable || this._container.visible))
                        this._markUnavailable();
                } catch {
                    // Keep the previous transform; geometry falls back to 0.
                }
            });
    }

    _resolveInternalMonitor() {
        const monitors = Main.layoutManager.monitors ?? [];
        try {
            const mm = global.backend?.get_monitor_manager?.();
            const idx = mm?.get_monitor_for_connector?.('DSI-1');
            if (Number.isInteger(idx)) {
                if (idx >= 0 && idx < monitors.length)
                    return monitors[idx];
                if (idx < 0 && monitors.length > 0)
                    return null;
            }
        } catch {
            // Fall through to DisplayConfig origin match / primaryMonitor.
        }
        if (this._dsiOrigin) {
            const match = monitors.find(
                m => m.x === this._dsiOrigin.x && m.y === this._dsiOrigin.y);
            if (match)
                return match;
        }
        if (this._dsiConnectorKnown && !this._dsiConnectorActive)
            return null;
        return Main.layoutManager.primaryMonitor ?? monitors[0] ?? null;
    }

    _layout() {
        const monitor = this._resolveInternalMonitor();
        if (!monitor || !this._container) {
            this._monitor = null;
            this._target = null;
            return;
        }
        this._monitor = monitor;
        this._container.set_position(monitor.x, monitor.y);
        this._container.set_size(monitor.width, monitor.height);
        this._dimLayer?.set_position(0, 0);
        this._dimLayer?.set_size(monitor.width, monitor.height);
        this._area.set_position(0, 0);
        this._area.set_size(monitor.width, monitor.height);
        const {cx, cy, radius} = sensorGeometry(
            this._rect, this._transform, monitor.width, monitor.height);
        this._target = {
            cx,
            cy,
            hitRadius: radius + RING_WIDTH / 2 + HIT_PADDING,
        };
        if (this._aperture) {
            const diameter = Math.round(radius * 2);
            this._aperture.set_size(diameter, diameter);
            this._aperture.set_position(
                Math.round(cx - diameter / 2),
                Math.round(cy - diameter / 2));
            this._aperture.set_style(
                `background-color: #ffffff; border-radius: ${Math.ceil(diameter / 2)}px;`);
        }
        if (this._icon) {
            const iconSize = Math.max(24, Math.round(radius * 1.15));
            this._icon.icon_size = iconSize;
            this._icon.set_size(iconSize, iconSize);
            this._icon.set_position(
                Math.round(cx - iconSize / 2),
                Math.round(cy - iconSize / 2));
        }
        this._area.queue_repaint();
    }

    _tick() {
        const now = GLib.get_monotonic_time();
        if (!parseActiveLease(readText(ACTIVE_LEASE), now)) {
            this._dismissed = false;
            if (this._active)
                this._finishHide();
            else
                this._exitingRelease = 0;
            return;
        }

        const wasActive = this._active;
        this._active = true;
        if (this._dismissed)
            return;
        const releaseTs = parseLightRelease(readText(LIGHT_RELEASE), now);
        if (releaseTs > 0) {
            if (this._exitingRelease !== releaseTs) {
                this._exitingRelease = releaseTs;
                this._pressed = false;
                this._uiReady = false;
                this._cancelUiReady();
                this._cancelPresentation();
                this._syncAperture();
                if (this._icon)
                    this._icon.visible = false;
                this._area?.queue_repaint();
                this._hideWhenHbmClears(releaseTs);
            }
            return;
        }
        this._exitingRelease = 0;
        if (!wasActive || (!this._container.visible && !this._unavailable))
            this._show(now);
        else if (this._container.visible)
            this._raise();
        if (this._uiReady && now >= this._nextPulse) {
            this._pulse(true);
            this._nextPulse = now + 250_000;
        }

        const token = parseLightRequest(readText(LIGHT_REQUEST), now);
        if (token !== this._lightToken) {
            this._lightToken = token;
            this._pressed = token > 0;
            this._presentedToken = 0;
            this._syncAperture();
            this._syncIcon();
            this._area.queue_repaint();
            if (token)
                this._schedulePresentation(token);
            else
                this._cancelPresentation();
        }
    }

    _markUnavailable() {
        this._unavailable = true;
        this._pressed = false;
        this._uiReady = false;
        this._cancelUiReady();
        this._cancelPresentation();
        this._setCapture(false);
        this._syncAperture();
        this._syncIcon();
        this._container?.hide();
        this._setTickInterval(TICK_IDLE_MS);
        this._pulse(false);
    }

    _show(now, queryTransform = true) {
        this._cancelDimOut();
        this._cancelUiReady();
        this._exitingRelease = 0;
        this._cancelPending = false;
        this._clearSwallow();
        this._hdrActive = readInt(`${BACKLIGHT_DIR}/hbm_nits`, 0) > 0;
        if (queryTransform)
            this._queryTransform();
        this._layout();
        if (!this._monitor) {
            this._markUnavailable();
            return;
        }
        this._unavailable = false;
        this._applySessionDim();
        this._container.show();
        this._raise();
        this._setCapture(true);
        this._pressed = false;
        this._uiReady = false;
        this._syncAperture();
        this._syncIcon();
        this._setTickInterval(TICK_ACTIVE_MS);
        this._area.queue_repaint();
        this._scheduleUiReady(now);
    }

    _finishHide() {
        this._cancelPresentation();
        this._cancelUiReady();
        this._cancelPending = false;
        this._active = false;
        this._unavailable = false;
        if (!this._swallowButton && !this._swallowTouchSeq)
            this._setCapture(false);
        this._hdrActive = false;
        this._pressed = false;
        this._uiReady = false;
        this._syncAperture();
        this._syncIcon();
        this._setTickInterval(TICK_IDLE_MS);
        this._lightToken = 0;
        this._presentedToken = 0;
        this._area?.queue_repaint();
        this._pulse(false);
        const releaseTs = this._exitingRelease ||
            parseLightRelease(readText(LIGHT_RELEASE), GLib.get_monotonic_time());
        if (!this._exitingRelease)
            this._hideWhenHbmClears(releaseTs);
        this._exitingRelease = 0;
    }

    _clearSwallow() {
        if (this._swallowTimeoutId) {
            GLib.source_remove(this._swallowTimeoutId);
            this._swallowTimeoutId = 0;
        }
        this._swallowButton = 0;
        this._swallowTouchSeq = null;
        if (!this._active || this._dismissed)
            this._setCapture(false);
    }

    _armSwallow(event) {
        this._clearSwallow();
        const type = event.type();
        if (type === Clutter.EventType.TOUCH_BEGIN)
            this._swallowTouchSeq = event.get_event_sequence();
        else if (type === Clutter.EventType.BUTTON_PRESS)
            this._swallowButton = event.get_button();
        if (!this._swallowTouchSeq && !this._swallowButton) {
            this._setCapture(false);
            return;
        }
        this._setCapture(true);
        this._swallowTimeoutId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, 1500, () => {
                this._swallowTimeoutId = 0;
                this._clearSwallow();
                return GLib.SOURCE_REMOVE;
            });
    }

    _dismiss(swallowEvent = null) {
        if (!this._active)
            return;
        if (this._sessionId) {
            this._cancelPending = false;
            this._callBroker('Cancel', new GLib.Variant('(s)', [this._sessionId]));
        } else {
            this._cancelPending = true;
            this._ensureSession();
        }
        this._dismissed = true;
        this._pressed = false;
        this._uiReady = false;
        this._cancelUiReady();
        this._syncAperture();
        if (swallowEvent)
            this._armSwallow(swallowEvent);
        else
            this._setCapture(false);
        this._setTickInterval(TICK_IDLE_MS);
        if (this._icon)
            this._icon.visible = false;
        this._area?.queue_repaint();
        this._cancelPresentation();
        this._hideWhenHbmClears();
    }

    _applySessionDim() {
        if (!this._dimLayer)
            return;
        this._cancelDimOut();
        this._dimLayer.remove_all_transitions();
        const alpha = computeHbmDimAlpha(this._hdrActive);
        if (alpha > 0) {
            this._dimLayer.opacity = Math.round(alpha * 255);
            this._dimActive = true;
        } else {
            this._dimLayer.opacity = 0;
            this._dimActive = false;
        }
    }

    _cancelUiReady() {
        if (this._uiReadyPaintId) {
            global.stage.disconnect(this._uiReadyPaintId);
            this._uiReadyPaintId = 0;
        }
        this._uiReadyPaints = 0;
    }

    // Wait for two painted frames so the SDR dim veil is scanned out before
    // el721 receives the UI lease and switches the OLED DDIC into HBM; 1 paint
    // can race KMS scanout and cause a single-frame 900 nit white flash.
    _scheduleUiReady(_now) {
        this._cancelUiReady();
        this._uiReadyPaints = 0;
        this._uiReadyPaintId = global.stage.connect('after-paint', () => {
            this._uiReadyPaints++;
            if (this._uiReadyPaints < 2) {
                this._area?.queue_repaint();
                return;
            }
            this._cancelUiReady();
            if (!this._active || this._dismissed || this._exitingRelease ||
                !this._container?.visible)
                return;
            this._uiReady = true;
            this._pulse(true);
            this._nextPulse = GLib.get_monotonic_time() + 250_000;
        });
    }

    _cancelDimOut() {
        if (this._dimOutTimerId) {
            GLib.source_remove(this._dimOutTimerId);
            this._dimOutTimerId = 0;
        }
        this._dimFadeGen++;
        this._dimLayer?.remove_all_transitions();
    }

    _hideDimNow() {
        this._cancelDimOut();
        if (this._dimLayer)
            this._dimLayer.opacity = 0;
        this._dimActive = false;
        if (!this._active || this._dismissed || this._exitingRelease)
            this._container?.hide();
    }

    _exitSettleMs() {
        const fps = readInt(`${BACKLIGHT_DIR}/vrr_fps`, 120);
        return fps <= 60 ? HBM_EXIT_SETTLE_60HZ_MS : HBM_EXIT_SETTLE_120HZ_MS;
    }

    // ana38407 exits FOD HBM with DCS 0x53 0x20 (DD=0, instant single-frame
    // handoff back to SDR) rather than a multi-frame dimming ramp.  Wait only
    // the remaining fraction of one TE frame after el721's last-release
    // timestamp, then drop the veil immediately so the screen neither flashes
    // white nor lingers dark.
    _clearDimAfterSettle(releaseTs = 0) {
        this._cancelDimOut();
        if (!this._dimLayer || !this._dimActive || this._dimLayer.opacity === 0) {
            this._hideDimNow();
            return;
        }
        const now = GLib.get_monotonic_time();
        const ts = releaseTs || parseLightRelease(readText(LIGHT_RELEASE), now);
        const settleMs = this._exitSettleMs();
        let delayMs = settleMs;
        if (ts > 0) {
            const elapsedMs = (now - ts) / 1000;
            delayMs = Math.max(0, Math.ceil(settleMs - elapsedMs));
        }
        if (delayMs === 0) {
            this._hideDimNow();
            return;
        }
        const gen = this._dimFadeGen;
        this._dimOutTimerId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, delayMs, () => {
                this._dimOutTimerId = 0;
                if (gen !== this._dimFadeGen)
                    return GLib.SOURCE_REMOVE;
                this._hideDimNow();
                return GLib.SOURCE_REMOVE;
            });
    }

    _hideWhenHbmClears(releaseTs = 0) {
        if (!this._dimLayer || !this._dimActive) {
            this._hideDimNow();
            return;
        }
        if (readInt(`${BACKLIGHT_DIR}/fod_mode`, 0) === 0) {
            this._clearDimAfterSettle(releaseTs);
            return;
        }
        this._cancelDimOut();
        const startedAt = GLib.get_monotonic_time();
        this._dimOutTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, HBM_EXIT_POLL_MS, () => {
            const waitedMs = (GLib.get_monotonic_time() - startedAt) / 1000;
            if (readInt(`${BACKLIGHT_DIR}/fod_mode`, 0) === 0 ||
                waitedMs >= HBM_EXIT_MAX_WAIT_MS) {
                this._dimOutTimerId = 0;
                this._clearDimAfterSettle(releaseTs);
                return GLib.SOURCE_REMOVE;
            }
            return GLib.SOURCE_CONTINUE;
        });
    }

    // Keep the overlay above the lock screen's lightbox, the GDM dialog, and
    // user-mode ModalDialog (polkit) lightboxes so none of them dim the optical
    // illumination circle.  The container stays non-reactive (input-transparent).
    _raise() {
        if (!this._container?.visible)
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

    _isSettingsPassthrough() {
        if (Main.sessionMode.currentMode !== 'user' || Main.modalCount > 0)
            return false;
        const win = global.display?.focus_window;
        if (!win)
            return false;
        const appId = win.get_gtk_application_id?.() ?? '';
        const wmClass = win.get_wm_class?.() ?? '';
        return appId === 'org.gnome.Settings' ||
            wmClass === 'org.gnome.Settings' ||
            wmClass === 'gnome-control-center';
    }

    _onCapturedEvent(event) {
        const type = event.type();
        if (this._swallowTouchSeq &&
            (type === Clutter.EventType.TOUCH_UPDATE ||
             type === Clutter.EventType.TOUCH_END ||
             type === Clutter.EventType.TOUCH_CANCEL) &&
            event.get_event_sequence() === this._swallowTouchSeq) {
            if (type === Clutter.EventType.TOUCH_END ||
                type === Clutter.EventType.TOUCH_CANCEL)
                this._clearSwallow();
            return Clutter.EVENT_STOP;
        }
        if (this._swallowButton &&
            type === Clutter.EventType.BUTTON_RELEASE &&
            event.get_button() === this._swallowButton) {
            this._clearSwallow();
            return Clutter.EVENT_STOP;
        }
        if (!this._active || this._dismissed || !this._container?.visible)
            return Clutter.EVENT_PROPAGATE;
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
        if (distance > target.hitRadius) {
            if (this._isSettingsPassthrough())
                return Clutter.EVENT_PROPAGATE;
            this._dismiss(event);
            return Clutter.EVENT_STOP;
        }
        return Clutter.EVENT_PROPAGATE;
    }

    _draw(area) {
        const cr = area.get_context();
        const [width, height] = area.get_surface_size();
        cr.setOperator(cairo.Operator.SOURCE);
        cr.setSourceRGBA(0, 0, 0, 0);
        cr.paint();
        if (this._active && this._pressed) {
            const {cx, cy, radius} = sensorGeometry(
                this._rect, this._transform, width, height);

            // Soft One UI-style cool glow halo outside the optical aperture;
            // the pure white 900 nit circle itself is rendered by _aperture.
            cr.setOperator(cairo.Operator.OVER);
            const halo = new cairo.RadialGradient(
                cx, cy, radius * 0.96, cx, cy, radius * 1.55);
            halo.addColorStopRGBA(0.0, 0.78, 0.93, 1.0, 0.52);
            halo.addColorStopRGBA(0.45, 0.65, 0.86, 1.0, 0.18);
            halo.addColorStopRGBA(1.0, 0.65, 0.86, 1.0, 0.0);
            cr.setSource(halo);
            cr.arc(cx, cy, radius * 1.55, 0, 2 * Math.PI);
            cr.fill();
        } else if (this._active) {
            const {cx, cy, radius} = sensorGeometry(
                this._rect, this._transform, width, height);

            // Subtle dark glass badge so the Adwaita fingerprint icon
            // stays legible on both light and dark wallpapers.
            cr.setOperator(cairo.Operator.OVER);
            cr.setSourceRGBA(0.04, 0.05, 0.08, 0.48);
            cr.arc(cx, cy, radius * 1.04, 0, 2 * Math.PI);
            cr.fill();

            cr.setSourceRGBA(1, 1, 1, 0.28);
            cr.setLineWidth(1.8);
            cr.arc(cx, cy, radius * 1.04, 0, 2 * Math.PI);
            cr.stroke();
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
                GLib.PRIORITY_DEFAULT, 16, () => {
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
                if (this._sessionId) {
                    if (this._cancelPending) {
                        this._cancelPending = false;
                        this._pulsePending = null;
                        this._callBroker('Pulse',
                            new GLib.Variant('(sb)', [this._sessionId, true]));
                        this._callBroker('Cancel',
                            new GLib.Variant('(s)', [this._sessionId]));
                    } else if (this._pulsePending !== null) {
                        const pending = this._pulsePending;
                        this._pulsePending = null;
                        this._callBroker('Pulse',
                            new GLib.Variant('(sb)', [this._sessionId, pending]));
                    }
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
