import io
import os
import signal
import socket
import sys
import tempfile
import threading
import unittest
from array import array
from pathlib import Path
from unittest.mock import patch
import chunked
import cost_stats
import hold
import sessions
import voice


class WaylandEnvTests(unittest.TestCase):
    def test_recovers_missing_wayland_and_niri_from_runtime_sockets(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp)
            wl_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            niri_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                wl_path = runtime / 'wayland-7'
                niri_path = runtime / 'niri.wayland-7.123.sock'
                wl_sock.bind(str(wl_path))
                niri_sock.bind(str(niri_path))
                with patch.dict(os.environ, {'XDG_RUNTIME_DIR': str(runtime)}, clear=True), \
                     patch.object(voice, '_systemd_user_env', return_value={}):
                    env = voice.wayland_env()
                self.assertEqual(env['WAYLAND_DISPLAY'], 'wayland-7')
                self.assertEqual(env['NIRI_SOCKET'], str(niri_path))
            finally:
                wl_sock.close()
                niri_sock.close()

    def test_prefers_valid_systemd_user_environment(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp)
            wl_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            niri_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                wl_path = runtime / 'wayland-2'
                niri_path = runtime / 'niri.wayland-2.456.sock'
                wl_sock.bind(str(wl_path))
                niri_sock.bind(str(niri_path))
                fake_sys = {
                    'WAYLAND_DISPLAY': 'wayland-2',
                    'NIRI_SOCKET': str(niri_path),
                    'XDG_CURRENT_DESKTOP': 'niri',
                }
                with patch.dict(os.environ, {'XDG_RUNTIME_DIR': str(runtime), 'WAYLAND_DISPLAY': 'wayland-stale'}, clear=True), \
                     patch.object(voice, '_systemd_user_env', return_value=fake_sys):
                    env = voice.wayland_env()
                self.assertEqual(env['WAYLAND_DISPLAY'], 'wayland-2')
                self.assertEqual(env['NIRI_SOCKET'], str(niri_path))
                self.assertEqual(env['XDG_CURRENT_DESKTOP'], 'niri')
            finally:
                wl_sock.close()
                niri_sock.close()


class ClipboardTests(unittest.TestCase):
    def test_copy_uses_stdin_retries_and_never_leaks_text_in_error(self):
        secret_text = 'Секретный продиктованный текст 12345'
        seen_cmds = []
        seen_inputs = []
        refreshes = []

        class FakeProc:
            def __init__(self, rc, stderr_msg, err_file):
                self._rc = rc
                self._stderr_msg = stderr_msg
                self._err_file = err_file
                self.stdin = io.BytesIO()
                self.stdin.close = self._capture

            def _capture(self):
                seen_inputs.append(self.stdin.getvalue())

            def wait(self, timeout=None):
                if self._stderr_msg:
                    self._err_file.write(self._stderr_msg)
                    self._err_file.flush()
                return self._rc

        outcomes = [(1, b'Failed to connect to a compositor\n'), (0, b'')]

        def fake_popen(cmd, stdin=None, stdout=None, stderr=None, env=None):
            seen_cmds.append(cmd)
            rc, msg = outcomes.pop(0)
            return FakeProc(rc, msg, stderr)

        def fake_env(refresh=False):
            refreshes.append(refresh)
            return {'WAYLAND_DISPLAY': 'wayland-1'}

        with patch.object(voice, 'wayland_env', side_effect=fake_env), \
             patch.object(voice.subprocess, 'Popen', side_effect=fake_popen), \
             patch.object(voice.time, 'sleep') as sleep:
            voice.copy_to_clipboard(secret_text)

        self.assertEqual(seen_cmds, [['wl-copy'], ['wl-copy']])
        self.assertEqual(seen_inputs, [secret_text.encode('utf-8')] * 2)
        self.assertEqual(refreshes, [False, True])
        sleep.assert_called_once()

        # Verify permanent failure error message never contains the dictated text.
        outcomes = [(1, b'Failed to connect to a compositor\n')] * 3
        with patch.object(voice, 'wayland_env', return_value={'WAYLAND_DISPLAY': 'wayland-1'}), \
             patch.object(voice.subprocess, 'Popen', side_effect=fake_popen), \
             patch.object(voice.time, 'sleep'):
            with self.assertRaises(RuntimeError) as ctx:
                voice.copy_to_clipboard(secret_text, attempts=3)
        self.assertNotIn(secret_text, str(ctx.exception))
        self.assertIn('Failed to connect to a compositor', str(ctx.exception))


class HoldControllerTests(unittest.TestCase):
    def test_normal_dictation_stops_immediately_and_reaps_finished_children(self):
        now = [10.0]
        sleeps = []

        class FakeProc:
            def __init__(self):
                self.rc = None
                self.signals = []

            def poll(self):
                return self.rc

            def send_signal(self, sig):
                self.signals.append(sig)

        procs = []

        def fake_popen(cmd, env=None):
            p = FakeProc()
            procs.append((cmd, env, p))
            return p

        def fake_sleep(dt):
            sleeps.append(dt)
            now[0] += dt

        ctrl = hold.HoldController(
            popen=fake_popen,
            env_provider=lambda: {'WAYLAND_DISPLAY': 'wayland-1'},
            clock=lambda: now[0],
            sleeper=fake_sleep,
        )
        ctrl.on_key(1)
        self.assertEqual(len(procs), 1)
        now[0] += 1.5  # Held for 1.5s
        ctrl.on_key(0)
        self.assertEqual(sleeps, [])
        self.assertEqual(procs[0][2].signals, [signal.SIGTERM])
        self.assertEqual(len(ctrl.finishing), 1)

        # Next press can start immediately even while previous process is still finishing API calls.
        ctrl.on_key(1)
        self.assertEqual(len(procs), 2)

        # When first process exits, reap() removes it so no zombies accumulate.
        procs[0][2].rc = 0
        ctrl.reap()
        self.assertEqual(ctrl.finishing, [])

    def test_quick_tap_waits_for_handler_warmup(self):
        now = [10.0]
        sleeps = []

        class FakeProc:
            def __init__(self):
                self.signals = []

            def poll(self):
                return None

            def send_signal(self, sig):
                self.signals.append(sig)

        proc = FakeProc()

        def fake_sleep(dt):
            sleeps.append(dt)
            now[0] += dt

        ctrl = hold.HoldController(
            popen=lambda cmd, env=None: proc,
            env_provider=lambda: {},
            clock=lambda: now[0],
            sleeper=fake_sleep,
            double_tap_seconds=0,
        )
        ctrl.on_key(1)
        now[0] += 0.05
        ctrl.on_key(0)
        self.assertGreaterEqual(sum(sleeps), 0.14)
        self.assertEqual(proc.signals, [signal.SIGTERM])

    def test_single_short_tap_stops_after_double_tap_window(self):
        now = [10.0]

        class FakeProc:
            def __init__(self):
                self.signals = []
                self.rc = None

            def poll(self):
                return self.rc

            def send_signal(self, sig):
                self.signals.append(sig)

        proc = FakeProc()
        ctrl = hold.HoldController(
            popen=lambda cmd, env=None: proc,
            env_provider=lambda: {},
            clock=lambda: now[0],
            sleeper=lambda dt: None,
            tap_max_seconds=0.35,
            double_tap_seconds=0.30,
        )
        ctrl.on_key(1)
        now[0] += 0.08
        ctrl.on_key(0)
        self.assertEqual(ctrl.state, 'pending_double')
        self.assertEqual(proc.signals, [])
        self.assertAlmostEqual(ctrl.next_timeout(0.5), 0.30, places=3)

        now[0] += 0.20
        ctrl.tick()
        self.assertEqual(ctrl.state, 'pending_double')
        self.assertEqual(proc.signals, [])

        now[0] += 0.12
        ctrl.tick()
        self.assertEqual(ctrl.state, 'idle')
        self.assertEqual(proc.signals, [signal.SIGTERM])

    def test_double_tap_locks_hands_free_until_next_press(self):
        now = [10.0]
        procs = []

        class FakeProc:
            def __init__(self):
                self.signals = []
                self.rc = None

            def poll(self):
                return self.rc

            def send_signal(self, sig):
                self.signals.append(sig)

        def fake_popen(cmd, env=None):
            p = FakeProc()
            procs.append(p)
            return p

        ctrl = hold.HoldController(
            popen=fake_popen,
            env_provider=lambda: {},
            clock=lambda: now[0],
            sleeper=lambda dt: None,
            tap_max_seconds=0.35,
            double_tap_seconds=0.30,
        )
        # Tap 1: down -> up
        ctrl.on_key(1)
        now[0] += 0.08
        ctrl.on_key(0)
        self.assertEqual(ctrl.state, 'pending_double')
        # Tap 2 within window: down -> locks hands-free; up -> stays recording
        now[0] += 0.12
        ctrl.on_key(1)
        self.assertEqual(ctrl.state, 'locked')
        self.assertEqual(len(procs), 1)
        now[0] += 0.07
        ctrl.on_key(0)
        self.assertEqual(ctrl.state, 'locked')
        self.assertEqual(procs[0].signals, [])
        # Dictating hands-free for 25 seconds...
        now[0] += 25.0
        ctrl.tick()
        self.assertEqual(ctrl.state, 'locked')
        self.assertEqual(procs[0].signals, [])
        # Tap 3: down stops immediately; up returns to idle without starting a new recording
        ctrl.on_key(1)
        self.assertEqual(ctrl.state, 'wait_release')
        self.assertEqual(procs[0].signals, [signal.SIGTERM])
        now[0] += 0.06
        ctrl.on_key(0)
        self.assertEqual(ctrl.state, 'idle')
        self.assertEqual(len(procs), 1)

        # Next normal press starts a fresh recording immediately
        now[0] += 0.15
        ctrl.on_key(1)
        self.assertEqual(ctrl.state, 'holding')
        self.assertEqual(len(procs), 2)

    def test_external_cancel_during_locked_mode_resets_to_idle(self):
        now = [10.0]

        class FakeProc:
            def __init__(self):
                self.rc = None
                self.signals = []

            def poll(self):
                return self.rc

            def send_signal(self, sig):
                self.signals.append(sig)

        proc = FakeProc()
        ctrl = hold.HoldController(
            popen=lambda cmd, env=None: proc,
            env_provider=lambda: {},
            clock=lambda: now[0],
            sleeper=lambda dt: None,
        )
        ctrl.on_key(1)
        now[0] += 0.08
        ctrl.on_key(0)
        now[0] += 0.10
        ctrl.on_key(1)
        now[0] += 0.05
        ctrl.on_key(0)
        self.assertEqual(ctrl.state, 'locked')
        # Simulate user clicking Cancel on the status capsule
        proc.rc = 1
        ctrl.tick()
        self.assertEqual(ctrl.state, 'idle')
        self.assertIsNone(ctrl.child)


class RecordingLockOverlapTests(unittest.TestCase):
    def test_recording_lock_releases_before_api_finishes(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = Path(tmp) / 'runtime'
            runtime.mkdir(mode=0o700)
            sess_root = Path(tmp) / 'sessions'
            tone = array('h', [3000, -3000] * int(16000 * 0.5 / 2))
            if sys.byteorder != 'little':
                tone.byteswap()
            pcm = tone.tobytes()

            read_fd, write_fd = os.pipe()
            os.write(write_fd, pcm)
            os.close(write_fd)

            handlers = {}
            lock_released_before_api = []

            class Process:
                stdout = os.fdopen(read_fd, 'rb')
                def poll(self):
                    return 0
                def wait(self, timeout=None):
                    handlers[signal.SIGTERM](signal.SIGTERM, None)
                    return 0
                def send_signal(self, value):
                    pass
                def terminate(self):
                    pass
                def kill(self):
                    pass

            def fake_transcribe(audio, api_key, language=None, return_usage=False):
                # At API time, recording.lock must already be free so a new recording can start.
                try:
                    with sessions.lock(runtime, 'recording.lock'):
                        lock_released_before_api.append(True)
                except RuntimeError:
                    lock_released_before_api.append(False)
                return ('Готово', {'cost': 0.001})

            proc = Process()
            with patch.object(voice, 'STATE', runtime), \
                 patch.object(sessions, 'ROOT', sess_root), \
                 patch.object(cost_stats, 'DIR', Path(tmp)), \
                 patch.object(cost_stats, 'FILE', Path(tmp) / 'costs.jsonl'), \
                 patch.object(chunked.signal, 'signal', side_effect=lambda sig, fn: handlers.update({sig: fn})), \
                 patch.object(voice, 'key', return_value='dummy'), \
                 patch.object(voice, 'focused_window', return_value=None), \
                 patch.object(chunked.status_ui, 'start'), \
                 patch.object(chunked.subprocess, 'Popen', return_value=proc), \
                 patch.object(voice, 'copy_to_clipboard'), \
                 patch.dict(os.environ, {'VELO_POLISH': '0'}), \
                 patch.object(voice, 'transcribe', side_effect=fake_transcribe), \
                 patch.object(sys, 'argv', ['chunked.py', '--insert']):
                rc = chunked.main()
            proc.stdout.close()
            self.assertEqual(rc, 0)
            self.assertEqual(lock_released_before_api, [True])


if __name__ == '__main__':
    unittest.main()
