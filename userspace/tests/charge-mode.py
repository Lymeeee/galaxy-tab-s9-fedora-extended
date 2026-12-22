#!/usr/bin/python3
# SPDX-License-Identifier: MIT
import importlib.machinery
import importlib.util
import os
import subprocess
import sys
import tempfile
import time
import unittest

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CHARGE_MODE_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-charge-mode')
GUARD_SCRIPT_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-suspend-charge-guard')


def load_charge_mode():
    loader = importlib.machinery.SourceFileLoader('gts9wifi_charge_mode', CHARGE_MODE_PATH)
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def make_mode(mod, tmpdir):
    mod.USB = os.path.join(tmpdir, 'usb')
    mod.BAT = os.path.join(tmpdir, 'bat')
    mod.LIMIT = os.path.join(tmpdir, 'charge_limit')
    mod.BYPASS = os.path.join(tmpdir, 'charge_bypass')
    mod.HOLD = os.path.join(tmpdir, 'charge_hold')
    mod.HOLD_STATUS = os.path.join(tmpdir, 'charge_hold_status')
    mod.FAST = os.path.join(tmpdir, 'fast_charge')
    mod.SWITCH = os.path.join(tmpdir, 'switch_hold')
    mod.FULL_BYPASS_SWITCH = os.path.join(tmpdir, 'switch_full_bypass')
    os.makedirs(mod.USB, exist_ok=True)
    os.makedirs(mod.BAT, exist_ok=True)

    mode = mod.ChargeMode.__new__(mod.ChargeMode)
    mode.engaged = False
    mode.saved_fast = None
    mode.saved_gsd = None
    mode.inhibit_fd = None
    mode.guard_inhibit_fd = None
    mode.guard_active = None
    mode.profile_cookie = None
    mode.wake_grace_until = 0.0
    mode.nopps_ac = False
    mode.sleeping = False
    mode.inhibit_backoff_until = 0.0
    mode.inhibit_err_logged = False
    mode.guard_err_logged = False
    mode.limit_settle_since = None
    return mode


def write(path, val):
    with open(path, 'w') as f:
        f.write(str(val) + '\n')


class FakeSystemBus:
    def __init__(self, exc):
        self.exc = exc
        self.calls = 0

    def call_with_unix_fd_list_sync(self, *args, **kwargs):
        self.calls += 1
        raise self.exc


class ChargeModeTests(unittest.TestCase):
    def test_limit_settling_and_guard_reason(self):
        mod = load_charge_mode()
        with tempfile.TemporaryDirectory() as d:
            mode = make_mode(mod, d)
            write(mod.USB + '/online', 1)
            write(mod.BAT + '/capacity', 90)
            write(mod.BAT + '/status', 'Charging')
            write(mod.LIMIT, 1)
            write(mod.BYPASS, 0)
            write(mod.FULL_BYPASS_SWITCH, 1)

            reason = mode.guard_reason()
            self.assertIsNotNone(reason)
            self.assertIn('settling', reason)

            # Simulate timeout expiry
            mode.limit_settle_since = time.monotonic() - mod.LIMIT_SETTLE_TIMEOUT_S - 1.0
            self.assertIsNone(mode.guard_reason())

            # Once status becomes Not charging, settling clears immediately
            write(mod.BAT + '/status', 'Not charging')
            self.assertIsNone(mode.guard_reason())
            self.assertIsNone(mode.limit_settle_since)

    def test_inhibit_backoff_and_dedupe(self):
        mod = load_charge_mode()
        with tempfile.TemporaryDirectory() as d:
            mode = make_mode(mod, d)
            err = mod.GLib.Error('OperationInProgress: already running')
            bus = FakeSystemBus(err)
            mode.system = bus

            mode.acquire_guard_inhibit('charge-limit cap=80% < 90%')
            self.assertEqual(bus.calls, 1)
            self.assertTrue(mode.guard_err_logged)
            self.assertGreater(mode.inhibit_backoff_until, time.monotonic())

            # Second call within backoff must not hit D-Bus
            mode.acquire_guard_inhibit('charge-limit cap=80% < 90%')
            mode.acquire_inhibit()
            self.assertEqual(bus.calls, 1)

    def test_bypass_prevents_hold_in_tick(self):
        mod = load_charge_mode()
        with tempfile.TemporaryDirectory() as d:
            mode = make_mode(mod, d)
            write(mod.USB + '/online', 1)
            write(mod.BAT + '/capacity', 50)
            write(mod.BAT + '/status', 'Not charging')
            write(mod.LIMIT, 1)
            write(mod.BYPASS, 1)
            write(mod.HOLD, 1)
            write(mod.SWITCH, 1)
            write(mod.FULL_BYPASS_SWITCH, 1)

            mode.tick()
            with open(mod.HOLD) as f:
                self.assertEqual(f.read().strip(), '0')


class SuspendChargeGuardTests(unittest.TestCase):
    def run_guard(self, online=1, bypass=0, cap=50, status='Charging',
                  limit=1, hold=0, full_bypass=1):
        with tempfile.TemporaryDirectory() as d:
            with open(GUARD_SCRIPT_PATH) as f:
                script = f.read()
            repl = {
                '/sys/class/power_supply/sm5714-usb/online': f'{d}/online',
                '/sys/bus/i2c/devices/6-0049/charge_bypass': f'{d}/bypass',
                '/sys/class/power_supply/sm5714-battery/capacity': f'{d}/cap',
                '/sys/class/power_supply/sm5714-battery/status': f'{d}/status',
                '/sys/bus/i2c/devices/6-0049/charge_limit': f'{d}/limit',
                '/sys/bus/i2c/devices/4-0063/charge_hold': f'{d}/hold',
                '/var/lib/gts9wifi/charge-full-bypass': f'{d}/full_bypass',
                '/usr/bin/logger': 'true',
            }
            for k, v in repl.items():
                script = script.replace(k, v)
            write(f'{d}/online', online)
            write(f'{d}/bypass', bypass)
            write(f'{d}/cap', cap)
            write(f'{d}/status', status)
            write(f'{d}/limit', limit)
            write(f'{d}/hold', hold)
            write(f'{d}/full_bypass', full_bypass)
            sp = os.path.join(d, 'guard.sh')
            with open(sp, 'w') as f:
                f.write(script)
            return subprocess.run(['sh', sp]).returncode

    def test_cases(self):
        self.assertEqual(self.run_guard(online=0, cap=50, limit=1, hold=1), 0)
        self.assertEqual(self.run_guard(online=1, bypass=1, cap=50, limit=1, hold=1), 0)
        self.assertEqual(self.run_guard(online=1, cap=85, limit=1, hold=0), 1)
        self.assertEqual(self.run_guard(online=1, cap=90, limit=1, hold=0), 0)
        self.assertEqual(self.run_guard(online=1, cap=80, limit=0, hold=1), 1)
        self.assertEqual(self.run_guard(online=1, cap=99, limit=0, full_bypass=1, status='Charging'), 1)
        self.assertEqual(self.run_guard(online=1, cap=100, limit=0, full_bypass=1, status='Full'), 0)


if __name__ == '__main__':
    unittest.main()
