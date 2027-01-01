// SPDX-License-Identifier: MIT
//
// Minimal top-bar system monitor for CPU, RAM and swap (zram).
//
// Displays three Adwaita-style symbolic icons only (no numbers in the panel),
// refreshing once per second.  Each icon stays white under normal load and
// switches to orange once usage reaches its configurable GSettings threshold.
// Tapping the indicator opens a lightweight status menu with exact values and
// a shortcut to the extension preferences.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const POLL_INTERVAL_SEC = 1;
const WARNING_CLASS = 'gts9-monitor-warning';
const INDICATOR_ID = 'gts9-system-monitor';

const KEY_ENABLED = 'system-monitor';
const KEY_SHOW_CPU = 'system-monitor-show-cpu';
const KEY_SHOW_RAM = 'system-monitor-show-ram';
const KEY_SHOW_SWAP = 'system-monitor-show-swap';
const KEY_CPU_THRESHOLD = 'system-monitor-cpu-threshold';
const KEY_RAM_THRESHOLD = 'system-monitor-ram-threshold';
const KEY_SWAP_THRESHOLD = 'system-monitor-swap-threshold';

const ITEM_KEYS = ['cpu', 'ram', 'swap'];
const SHOW_KEY_MAP = {
    cpu: KEY_SHOW_CPU,
    ram: KEY_SHOW_RAM,
    swap: KEY_SHOW_SWAP,
};

const decoder = new TextDecoder();

function readTextFile(path) {
    try {
        const [ok, bytes] = GLib.file_get_contents(path);
        return ok ? decoder.decode(bytes) : null;
    } catch {
        return null;
    }
}

export class SystemMonitor {
    constructor(settings, extensionPath, openPreferences) {
        this._settings = settings;
        this._extensionPath = extensionPath;
        this._openPreferences = openPreferences;

        this._indicator = null;
        this._icons = null;
        this._menuItems = null;
        this._timerId = 0;
        this._settingsIds = [];
        this._menuOpenId = 0;

        this._prevTotal = null;
        this._prevIdle = null;
        this._warnState = {cpu: false, ram: false, swap: false};
        this._lastValues = {cpu: 0, ram: 0, swap: 0, ramUsedGiB: 0, ramTotalGiB: 0, swapUsedGiB: 0, swapTotalGiB: 0};
    }

    enable() {
        const keys = [
            KEY_ENABLED,
            KEY_SHOW_CPU,
            KEY_SHOW_RAM,
            KEY_SHOW_SWAP,
            KEY_CPU_THRESHOLD,
            KEY_RAM_THRESHOLD,
            KEY_SWAP_THRESHOLD,
        ];
        for (const key of keys) {
            const id = this._settings.connect(`changed::${key}`, () => {
                if (key === KEY_ENABLED || key === KEY_SHOW_CPU ||
                    key === KEY_SHOW_RAM || key === KEY_SHOW_SWAP)
                    this._syncEnabled();
                else
                    this._applyWarningColors();
            });
            this._settingsIds.push(id);
        }
        this._syncEnabled();
    }

    _anyVisible() {
        return ITEM_KEYS.some(k => this._settings.get_boolean(SHOW_KEY_MAP[k]));
    }

    _syncVisibility() {
        if (!this._icons || !this._menuItems)
            return;
        for (const key of ITEM_KEYS) {
            const show = this._settings.get_boolean(SHOW_KEY_MAP[key]);
            this._icons[key].visible = show;
            this._menuItems[key].visible = show;
        }
    }

    _syncEnabled() {
        if (this._settings.get_boolean(KEY_ENABLED) && this._anyVisible()) {
            this._start();
            this._syncVisibility();
        } else {
            this._stop();
        }
    }

    _start() {
        if (this._indicator)
            return;

        const isZh = GLib.get_language_names().some(l => l.startsWith('zh'));
        const indicator = new PanelMenu.Button(0.0,
            isZh ? '系统资源监视' : 'System Resource Monitor', false);
        indicator.add_style_class_name('gts9-monitor-button');
        indicator.accessible_name = isZh ? 'CPU、内存与 Swap 监视' : 'CPU, RAM and Swap Monitor';

        const box = new St.BoxLayout({
            style_class: 'panel-status-indicators-box gts9-monitor-box',
        });

        const makeIcon = filename => {
            const path = GLib.build_filenamev([this._extensionPath, 'icons', filename]);
            const gicon = Gio.icon_new_for_string(path);
            return new St.Icon({
                gicon,
                style_class: 'system-status-icon gts9-monitor-icon',
            });
        };

        this._icons = {
            cpu: makeIcon('gts9-cpu-symbolic.svg'),
            ram: makeIcon('gts9-ram-symbolic.svg'),
            swap: makeIcon('gts9-swap-symbolic.svg'),
        };
        box.add_child(this._icons.cpu);
        box.add_child(this._icons.ram);
        box.add_child(this._icons.swap);
        indicator.add_child(box);

        const makeReadoutItem = text => {
            const item = new PopupMenu.PopupMenuItem(text, {reactive: false});
            item.add_style_class_name('gts9-monitor-menu-item');
            return item;
        };

        this._menuItems = {
            cpu: makeReadoutItem('CPU'),
            ram: makeReadoutItem('RAM'),
            swap: makeReadoutItem('Swap'),
        };
        indicator.menu.addMenuItem(this._menuItems.cpu);
        indicator.menu.addMenuItem(this._menuItems.ram);
        indicator.menu.addMenuItem(this._menuItems.swap);
        indicator.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        const prefsItem = new PopupMenu.PopupMenuItem(
            isZh ? '监视设置…' : 'Monitor Settings…');
        prefsItem.connect('activate', () => {
            try {
                this._openPreferences();
            } catch (e) {
                logError(e, 'gts9wifi: cannot open extension preferences');
            }
        });
        indicator.menu.addMenuItem(prefsItem);

        this._menuOpenId = indicator.menu.connect('open-state-changed',
            (_menu, open) => {
                if (open)
                    this._updateMenuLabels();
            });

        this._indicator = indicator;
        this._warnState = {cpu: false, ram: false, swap: false};
        this._prevTotal = null;
        this._prevIdle = null;
        this._syncVisibility();
        Main.panel.addToStatusArea(INDICATOR_ID, indicator, 1, 'right');

        this._update();
        this._timerId = GLib.timeout_add_seconds(
            GLib.PRIORITY_DEFAULT, POLL_INTERVAL_SEC, () => {
                this._update();
                return GLib.SOURCE_CONTINUE;
            });
    }

    _stop() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
        if (this._indicator) {
            if (this._menuOpenId) {
                this._indicator.menu.disconnect(this._menuOpenId);
                this._menuOpenId = 0;
            }
            this._indicator.destroy();
            this._indicator = null;
        }
        this._icons = null;
        this._menuItems = null;
        this._prevTotal = null;
        this._prevIdle = null;
        this._warnState = {cpu: false, ram: false, swap: false};
    }

    _sampleCpu() {
        const text = readTextFile('/proc/stat');
        if (!text)
            return null;
        const newline = text.indexOf('\n');
        const line = newline >= 0 ? text.slice(0, newline) : text;
        const parts = line.trim().split(/\s+/);
        if (parts[0] !== 'cpu' || parts.length < 5)
            return null;

        let total = 0;
        for (let i = 1; i < Math.min(parts.length, 9); i++)
            total += Number(parts[i]) || 0;
        const idle = (Number(parts[4]) || 0) + (Number(parts[5]) || 0);

        if (this._prevTotal === null || this._prevIdle === null) {
            this._prevTotal = total;
            this._prevIdle = idle;
            return 0;
        }

        const totalDelta = total - this._prevTotal;
        const idleDelta = idle - this._prevIdle;
        this._prevTotal = total;
        this._prevIdle = idle;

        if (totalDelta <= 0)
            return 0;
        const busy = Math.max(0, totalDelta - idleDelta);
        return Math.min(100, (busy / totalDelta) * 100);
    }

    _sampleMemory() {
        const text = readTextFile('/proc/meminfo');
        if (!text)
            return null;

        let memTotal = 0;
        let memAvail = -1;
        let memFree = 0;
        let buffers = 0;
        let cached = 0;
        let swapTotal = 0;
        let swapFree = 0;

        for (const line of text.split('\n')) {
            if (line.startsWith('MemTotal:'))
                memTotal = parseInt(line.slice(9), 10) || 0;
            else if (line.startsWith('MemAvailable:'))
                memAvail = parseInt(line.slice(13), 10) || 0;
            else if (line.startsWith('MemFree:'))
                memFree = parseInt(line.slice(8), 10) || 0;
            else if (line.startsWith('Buffers:'))
                buffers = parseInt(line.slice(8), 10) || 0;
            else if (line.startsWith('Cached:'))
                cached = parseInt(line.slice(7), 10) || 0;
            else if (line.startsWith('SwapTotal:'))
                swapTotal = parseInt(line.slice(10), 10) || 0;
            else if (line.startsWith('SwapFree:'))
                swapFree = parseInt(line.slice(9), 10) || 0;
        }

        if (memAvail < 0)
            memAvail = memFree + buffers + cached;

        const ramUsed = Math.max(0, memTotal - memAvail);
        const swapUsed = Math.max(0, swapTotal - swapFree);
        const kibToGiB = 1024 * 1024;

        return {
            ramPct: memTotal > 0 ? Math.min(100, (ramUsed / memTotal) * 100) : 0,
            swapPct: swapTotal > 0 ? Math.min(100, (swapUsed / swapTotal) * 100) : 0,
            ramUsedGiB: ramUsed / kibToGiB,
            ramTotalGiB: memTotal / kibToGiB,
            swapUsedGiB: swapUsed / kibToGiB,
            swapTotalGiB: swapTotal / kibToGiB,
        };
    }

    _update() {
        if (!this._icons)
            return;

        const cpu = this._sampleCpu();
        const mem = this._sampleMemory();
        if (cpu !== null)
            this._lastValues.cpu = cpu;
        if (mem !== null) {
            this._lastValues.ram = mem.ramPct;
            this._lastValues.swap = mem.swapPct;
            this._lastValues.ramUsedGiB = mem.ramUsedGiB;
            this._lastValues.ramTotalGiB = mem.ramTotalGiB;
            this._lastValues.swapUsedGiB = mem.swapUsedGiB;
            this._lastValues.swapTotalGiB = mem.swapTotalGiB;
        }

        this._applyWarningColors();
        if (this._indicator?.menu.isOpen)
            this._updateMenuLabels();
    }

    _applyWarningColors() {
        if (!this._icons)
            return;

        const cpuThreshold = this._settings.get_int(KEY_CPU_THRESHOLD);
        const ramThreshold = this._settings.get_int(KEY_RAM_THRESHOLD);
        const swapThreshold = this._settings.get_int(KEY_SWAP_THRESHOLD);

        const next = {
            cpu: this._lastValues.cpu >= cpuThreshold,
            ram: this._lastValues.ram >= ramThreshold,
            swap: this._lastValues.swap >= swapThreshold,
        };

        for (const key of ['cpu', 'ram', 'swap']) {
            if (next[key] === this._warnState[key])
                continue;
            this._warnState[key] = next[key];
            if (next[key])
                this._icons[key].add_style_class_name(WARNING_CLASS);
            else
                this._icons[key].remove_style_class_name(WARNING_CLASS);
        }
    }

    _updateMenuLabels() {
        if (!this._menuItems)
            return;

        const v = this._lastValues;
        const cpuT = this._settings.get_int(KEY_CPU_THRESHOLD);
        const ramT = this._settings.get_int(KEY_RAM_THRESHOLD);
        const swapT = this._settings.get_int(KEY_SWAP_THRESHOLD);

        this._menuItems.cpu.label.text =
            `CPU: ${Math.round(v.cpu)}%  (${cpuT}%)`;
        this._menuItems.ram.label.text =
            `RAM: ${Math.round(v.ram)}%  ${v.ramUsedGiB.toFixed(1)} / ${v.ramTotalGiB.toFixed(1)} GiB  (${ramT}%)`;
        this._menuItems.swap.label.text =
            `Swap (zram): ${Math.round(v.swap)}%  ${v.swapUsedGiB.toFixed(1)} / ${v.swapTotalGiB.toFixed(1)} GiB  (${swapT}%)`;
    }

    disable() {
        this._stop();
        for (const id of this._settingsIds)
            this._settings.disconnect(id);
        this._settingsIds = [];
    }
}
