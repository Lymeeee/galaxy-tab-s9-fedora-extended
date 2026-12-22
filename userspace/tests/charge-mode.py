#!/usr/bin/python3
# SPDX-License-Identifier: MIT
import importlib.machinery
import importlib.util
import os
import subprocess
import tempfile
import time
import unittest

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CHARGE_MODE_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-charge-mode')
GUARD_SCRIPT_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-suspend-charge-guard')
CHARGE_GUARD_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-charge-guard')
DEVICE_CTRL_PATH = os.path.join(REPO_ROOT, 'userspace/tree/usr/libexec/gts9wifi-device-control')


def load_charge_mode():
    loader = importlib.machinery.SourceFileLoader('gts9wifi_charge_mode', CHARGE_MODE_PATH)
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def make_mode(mod, tmpdir):
    mod.USB = os.path.join(tmpdir, 'usb')
    mod.BAT = os.path.join(tmpdir, 'bat')
    mod.END_THRESHOLD = os.path.join(mod.BAT, 'charge_control_end_threshold')
    mod.LIMIT = os.path.join(tmpdir, 'charge_limit')
    mod.BYPASS = os.path.join(tmpdir, 'charge_bypass')
    mod.HOLD = os.path.join(tmpdir, 'charge_hold')
    mod.HOLD_STATUS = os.path.join(tmpdir, 'charge_hold_status')
    mod.FAST = os.path.join(tmpdir, 'fast_charge')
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


def read(path):
    with open(path) as f:
        return f.read().strip()


class FakeSystemBus:
    def __init__(self, exc):
        self.exc = exc
        self.calls = 0

    def call_with_unix_fd_list_sync(self, *args, **kwargs):
        self.calls += 1
        raise self.exc


class ChargeModeTests(unittest.TestCase):
    def test_limit_tiers_and_settling(self):
        mod = load_charge_mode()
        with tempfile.TemporaryDirectory() as d:
            mode = make_mode(mod, d)
            write(mod.USB + '/online', 1)
            write(mod.BYPASS, 0)

            for thr in (50, 80, 90):
                write(mod.END_THRESHOLD, thr)
                write(mod.BAT + '/capacity', thr - 1)
                write(mod.BAT + '/status', 'Charging')
                reason = mode.guard_reason()
                self.assertIsNotNone(reason)
                self.assertIn(f'< {thr}%', reason)

                write(mod.BAT + '/capacity', thr)
                reason = mode.guard_reason()
                self.assertIsNotNone(reason)
                self.assertIn('settling', reason)

                write(mod.BAT + '/status', 'Not charging')
                self.assertIsNone(mode.guard_reason())
                self.assertIsNone(mode.limit_settle_since)

            # off / 100 mode always keeps full-bypass guard active below 100%
            write(mod.END_THRESHOLD, 100)
            write(mod.BAT + '/capacity', 90)
            write(mod.BAT + '/status', 'Charging')
            self.assertIn('full-bypass', mode.guard_reason())
            self.assertEqual(mod.pps_threshold(), 90)

            # Timeout expires settling
            write(mod.END_THRESHOLD, 80)
            write(mod.BAT + '/capacity', 80)
            write(mod.BAT + '/status', 'Charging')
            self.assertIn('settling', mode.guard_reason())
            mode.limit_settle_since = time.monotonic() - mod.LIMIT_SETTLE_TIMEOUT_S - 1.0
            self.assertIsNone(mode.guard_reason())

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
            write(mod.END_THRESHOLD, 90)
            write(mod.BYPASS, 1)
            write(mod.HOLD, 1)

            mode.tick()
            self.assertEqual(read(mod.HOLD), '0')


class SuspendChargeGuardTests(unittest.TestCase):
    def run_guard(self, online=1, bypass=0, cap=50, status='Charging',
                  end_thr=90, hold=0):
        with tempfile.TemporaryDirectory() as d:
            with open(GUARD_SCRIPT_PATH) as f:
                script = f.read()
            repl = {
                '/sys/class/power_supply/sm5714-usb/online': f'{d}/online',
                '/sys/bus/i2c/devices/6-0049/charge_bypass': f'{d}/bypass',
                '/sys/class/power_supply/sm5714-battery/capacity': f'{d}/cap',
                '/sys/class/power_supply/sm5714-battery/status': f'{d}/status',
                '/sys/class/power_supply/sm5714-battery/charge_control_end_threshold': f'{d}/end_thr',
                '/sys/bus/i2c/devices/6-0049/charge_limit': f'{d}/limit',
                '/sys/bus/i2c/devices/4-0063/charge_hold': f'{d}/hold',
                '/usr/bin/logger': 'true',
            }
            for k, v in repl.items():
                script = script.replace(k, v)
            write(f'{d}/online', online)
            write(f'{d}/bypass', bypass)
            write(f'{d}/cap', cap)
            write(f'{d}/status', status)
            write(f'{d}/end_thr', end_thr)
            write(f'{d}/limit', 1 if end_thr < 100 else 0)
            write(f'{d}/hold', hold)
            sp = os.path.join(d, 'guard.sh')
            with open(sp, 'w') as f:
                f.write(script)
            return subprocess.run(['sh', sp]).returncode

    def test_cases(self):
        self.assertEqual(self.run_guard(online=0, cap=50, end_thr=90, hold=1), 0)
        self.assertEqual(self.run_guard(online=1, bypass=1, cap=50, end_thr=90, hold=1), 0)
        self.assertEqual(self.run_guard(online=1, cap=49, end_thr=50, hold=0), 1)
        self.assertEqual(self.run_guard(online=1, cap=50, end_thr=50, hold=0), 0)
        self.assertEqual(self.run_guard(online=1, cap=79, end_thr=80, hold=0), 1)
        self.assertEqual(self.run_guard(online=1, cap=80, end_thr=80, hold=0), 0)
        self.assertEqual(self.run_guard(online=1, cap=85, end_thr=90, hold=0), 1)
        self.assertEqual(self.run_guard(online=1, cap=90, end_thr=90, hold=0), 0)
        self.assertEqual(self.run_guard(online=1, cap=99, end_thr=100, status='Charging'), 1)
        self.assertEqual(self.run_guard(online=1, cap=100, end_thr=100, status='Full'), 0)
        self.assertEqual(self.run_guard(online=1, cap=49, end_thr=50, hold=1), 1)
        self.assertEqual(self.run_guard(online=1, cap=50, end_thr=50, hold=1), 0)


class ChargeGuardTests(unittest.TestCase):
    def test_always_on_when_off_and_clears_under_tier(self):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(f'{d}/bat', exist_ok=True)
            os.makedirs(f'{d}/usb', exist_ok=True)
            with open(CHARGE_GUARD_PATH) as f:
                script = f.read()
            repl = {
                '/var/lib/gts9wifi/charge-full-bypass.latched': f'{d}/latch',
                '/sys/class/power_supply/sm5714-battery': f'{d}/bat',
                '/sys/class/power_supply/sm5714-usb': f'{d}/usb',
                '/sys/bus/i2c/devices/6-0049/charge_bypass': f'{d}/bypass',
            }
            for k, v in repl.items():
                script = script.replace(k, v)
            sp = os.path.join(d, 'cg.sh')
            with open(sp, 'w') as f:
                f.write(script)
            write(f'{d}/usb/online', 1)
            write(f'{d}/bat/capacity', 100)
            write(f'{d}/bat/status', 'Full')
            write(f'{d}/bat/charge_control_end_threshold', 100)
            write(f'{d}/bypass', 0)

            subprocess.run(['sh', sp], check=True)
            self.assertEqual(read(f'{d}/bypass'), '1')
            self.assertTrue(os.path.exists(f'{d}/latch'))

            # Release at <= 95%
            write(f'{d}/bat/capacity', 95)
            write(f'{d}/bat/status', 'Charging')
            subprocess.run(['sh', sp], check=True)
            self.assertEqual(read(f'{d}/bypass'), '0')
            self.assertFalse(os.path.exists(f'{d}/latch'))

            # Re-engage then switch to 80% tier: guard must clear latch/bypass
            write(f'{d}/bat/capacity', 100)
            write(f'{d}/bat/status', 'Full')
            subprocess.run(['sh', sp], check=True)
            self.assertEqual(read(f'{d}/bypass'), '1')
            write(f'{d}/bat/charge_control_end_threshold', 80)
            subprocess.run(['sh', sp], check=True)
            self.assertEqual(read(f'{d}/bypass'), '0')
            self.assertFalse(os.path.exists(f'{d}/latch'))


class DeviceControlTests(unittest.TestCase):
    def test_tiers_and_legacy_compat(self):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(f'{d}/state', exist_ok=True)
            os.makedirs(f'{d}/bat', exist_ok=True)
            with open(DEVICE_CTRL_PATH) as f:
                script = f.read()
            repl = {
                '/var/lib/gts9wifi': f'{d}/state',
                '/sys/class/power_supply/sm5714-battery': f'{d}/bat',
                '/sys/bus/i2c/devices/6-0049/fast_charge': f'{d}/fast',
                '/sys/bus/i2c/devices/6-0049/charge_bypass': f'{d}/bypass',
            }
            for k, v in repl.items():
                script = script.replace(k, v)
            sp = os.path.join(d, 'dc.sh')
            with open(sp, 'w') as f:
                f.write(script)
            write(f'{d}/fast', 0)
            write(f'{d}/bypass', 1)
            write(f'{d}/bat/charge_control_end_threshold', 100)
            write(f'{d}/bat/charge_control_start_threshold', 85)
            write(f'{d}/state/charge-limit', 1)

            out = subprocess.check_output(['sh', sp, 'list'], text=True)
            names = [line.split('\t')[0] for line in out.splitlines() if line]
            self.assertEqual(names, ['charge-limit'])

            subprocess.run(['sh', sp, 'apply'], check=True)
            self.assertEqual(read(f'{d}/fast'), '1')
            self.assertEqual(read(f'{d}/bat/charge_control_end_threshold'), '90')
            self.assertEqual(read(f'{d}/bat/charge_control_start_threshold'), '85')
            self.assertEqual(read(f'{d}/bypass'), '0')

            for arg, expected, end, start in (
                ('1', '90', '90', '85'),
                ('80', '80', '80', '75'),
                ('60', '50', '50', '45'),
                ('50', '50', '50', '45'),
                ('0', 'off', '100', '85'),
            ):
                subprocess.run(['sh', sp, 'set', 'charge-limit', arg], check=True)
                self.assertEqual(read(f'{d}/bat/charge_control_end_threshold'), end)
                self.assertEqual(read(f'{d}/bat/charge_control_start_threshold'), start)
                self.assertEqual(read(f'{d}/state/charge-limit'), expected)
                got = subprocess.check_output(['sh', sp, 'get', 'charge-limit'], text=True).strip()
                self.assertEqual(got, expected)
            self.assertEqual(read(f'{d}/bypass'), '0')


if __name__ == '__main__':
    unittest.main()
