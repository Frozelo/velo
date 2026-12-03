#!/usr/bin/env python3
"""Watch keyd's virtual F24: press records, release stops."""
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time
import voice

VOICE = Path(__file__).with_name('voice.py')
CHUNKED = Path(__file__).with_name('chunked.py')
MIN_HANDLER_WARMUP = 0.20
DEFAULT_TAP_MAX_SECONDS = 0.35
DEFAULT_DOUBLE_TAP_SECONDS = 0.30


class HoldController:
    def __init__(
        self,
        popen=subprocess.Popen,
        env_provider=voice.wayland_env,
        clock=time.monotonic,
        sleeper=time.sleep,
        tap_max_seconds=None,
        double_tap_seconds=None,
    ):
        self.popen = popen
        self.env_provider = env_provider
        self.clock = clock
        self.sleeper = sleeper
        self.tap_max_seconds = (
            float(os.environ.get('VELO_TAP_MAX_MS', str(int(DEFAULT_TAP_MAX_SECONDS * 1000)))) / 1000.0
            if tap_max_seconds is None
            else float(tap_max_seconds)
        )
        self.double_tap_seconds = (
            float(os.environ.get('VELO_DOUBLE_TAP_MS', str(int(DEFAULT_DOUBLE_TAP_SECONDS * 1000)))) / 1000.0
            if double_tap_seconds is None
            else float(double_tap_seconds)
        )
        self.child = None
        self.state = 'idle'  # idle | holding | pending_double | locked | wait_release
        self.pressed_at = 0.0
        self.pending_stop_at = None
        self.finishing = []

    def command(self):
        if os.environ.get('VELO_MODE') == 'batch':
            return [sys.executable, str(VOICE), 'record']
        return [sys.executable, str(CHUNKED), '--insert']

    def reap(self):
        still_running = []
        for proc in self.finishing:
            if proc.poll() is None:
                still_running.append(proc)
        self.finishing = still_running
        if self.child is not None and self.child.poll() is not None:
            self.child = None
            if self.state in ('holding', 'pending_double', 'locked'):
                self.state = 'idle'
                self.pending_stop_at = None

    def _stop_child(self):
        proc = self.child
        self.child = None
        self.pending_stop_at = None
        if proc is None:
            return
        if proc.poll() is None:
            # Only wait for signal handler installation on very brief taps;
            # normal dictations stop immediately with zero extra latency.
            deadline = self.pressed_at + MIN_HANDLER_WARMUP
            while proc.poll() is None:
                remaining = deadline - self.clock()
                if remaining <= 1e-4:
                    break
                self.sleeper(min(0.02, remaining))
            if proc.poll() is None:
                try:
                    proc.send_signal(signal.SIGTERM)
                except OSError:
                    pass
        if proc.poll() is None:
            self.finishing.append(proc)

    def next_timeout(self, default=0.5):
        if self.state == 'pending_double' and self.pending_stop_at is not None:
            return max(0.01, min(default, self.pending_stop_at - self.clock()))
        return default

    def tick(self):
        self.reap()
        if self.state == 'pending_double' and self.pending_stop_at is not None:
            if self.clock() >= self.pending_stop_at - 1e-4:
                self._stop_child()
                self.state = 'idle'

    def on_key(self, value):
        self.tick()
        now = self.clock()
        if value == 1:
            if self.state == 'locked':
                # Single press stops hands-free recording immediately.
                self._stop_child()
                self.state = 'wait_release'
            elif self.state == 'pending_double' and self.child is not None and self.child.poll() is None:
                # Second tap within the double-tap window latches hands-free mode.
                self.state = 'locked'
                self.pending_stop_at = None
                voice.notify('Режим свободных рук активен. Нажми клавишу ещё раз, чтобы закончить.')
            elif self.state == 'idle' and self.child is None:
                self.child = self.popen(self.command(), env=self.env_provider())
                self.pressed_at = now
                self.state = 'holding'
        elif value == 0:
            if self.state == 'wait_release':
                self.state = 'idle'
            elif self.state == 'locked':
                # Ignore release of the second tap while hands-free mode is active.
                pass
            elif self.state == 'holding' and self.child is not None:
                held = now - self.pressed_at
                if self.double_tap_seconds > 0 and held < self.tap_max_seconds:
                    self.state = 'pending_double'
                    self.pending_stop_at = now + self.double_tap_seconds
                else:
                    self._stop_child()
                    self.state = 'idle'

    def stop_active(self):
        self._stop_child()
        self.state = 'idle'
        self.reap()


def main():
    from evdev import InputDevice, ecodes, list_devices

    running = True

    def shutdown(signum, frame):
        nonlocal running
        running = False

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    controller = HoldController()
    while running:
        controller.tick()
        device = None
        for path in list_devices():
            try:
                candidate = InputDevice(path)
                if candidate.name == 'keyd virtual keyboard' and ecodes.KEY_F24 in candidate.capabilities().get(ecodes.EV_KEY, []):
                    device = candidate
                    break
                candidate.close()
            except OSError:
                pass
        if device is None:
            time.sleep(2)
            continue
        try:
            while running:
                controller.tick()
                if not select.select([device], [], [], controller.next_timeout(0.5))[0]:
                    continue
                for event in device.read():
                    if event.type != ecodes.EV_KEY or event.code != ecodes.KEY_F24:
                        continue
                    controller.on_key(event.value)
        except OSError:
            pass
        finally:
            device.close()
            controller.stop_active()


if __name__ == '__main__':
    main()
