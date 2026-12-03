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


class HoldController:
    def __init__(self, popen=subprocess.Popen, env_provider=voice.wayland_env, clock=time.monotonic, sleeper=time.sleep):
        self.popen = popen
        self.env_provider = env_provider
        self.clock = clock
        self.sleeper = sleeper
        self.child = None
        self.pressed_at = 0.0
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

    def on_key(self, value):
        self.reap()
        if value == 1 and self.child is None:
            self.child = self.popen(self.command(), env=self.env_provider())
            self.pressed_at = self.clock()
        elif value == 0 and self.child is not None:
            proc = self.child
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
            self.child = None

    def stop_active(self):
        if self.child is not None and self.child.poll() is None:
            try:
                self.child.send_signal(signal.SIGTERM)
            except OSError:
                pass
            self.finishing.append(self.child)
        self.child = None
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
        controller.reap()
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
                controller.reap()
                if not select.select([device], [], [], 0.5)[0]:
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
