#!/usr/bin/env python3
"""Small Linux push-to-toggle dictation prototype using OpenRouter."""
import argparse
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
import wave
import providers

STATE = Path(os.environ.get('XDG_RUNTIME_DIR', '/tmp')) / f'voice-dictation-{os.getuid()}'
MODEL = os.environ.get('VOICE_MODEL', 'openai/whisper-large-v3-turbo')
TERMINAL_APP_IDS = (
    'kitty',
    'alacritty',
    'org.gnome.terminal',
    'com.mitchellh.ghostty',
    'foot',
    'wezterm',
    'org.wezfurlong.wezterm',
    'konsole',
    'org.kde.konsole',
    'rio',
)


def notify(message):
    print(f'Velo: {message}', file=sys.stderr, flush=True)


def _is_socket(path):
    try:
        return stat.S_ISSOCK(Path(path).stat().st_mode)
    except OSError:
        return False


def _wayland_socket_valid(display, runtime_dir):
    if not display:
        return False
    candidate = Path(display) if os.path.isabs(display) else Path(runtime_dir) / display
    return _is_socket(candidate)


def _systemd_user_env():
    try:
        out = subprocess.check_output(
            ['systemctl', '--user', 'show-environment'],
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=2,
        )
    except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired):
        return {}
    result = {}
    for line in out.splitlines():
        if '=' in line:
            k, v = line.split('=', 1)
            result[k] = v
    return result


def wayland_env(refresh=False):
    """Return environment with valid WAYLAND_DISPLAY and NIRI_SOCKET even if service started pre-session."""
    env = dict(os.environ)
    runtime_dir = env.get('XDG_RUNTIME_DIR') or f'/run/user/{os.getuid()}'
    env.setdefault('XDG_RUNTIME_DIR', runtime_dir)
    wayland_ok = not refresh and _wayland_socket_valid(env.get('WAYLAND_DISPLAY'), runtime_dir)
    niri_ok = not refresh and bool(env.get('NIRI_SOCKET')) and _is_socket(env.get('NIRI_SOCKET'))
    if not wayland_ok or not niri_ok:
        sys_env = _systemd_user_env()
        for var in ('DISPLAY', 'XDG_CURRENT_DESKTOP', 'XDG_SESSION_TYPE'):
            if sys_env.get(var) and (refresh or not env.get(var)):
                env[var] = sys_env[var]
        if not wayland_ok and _wayland_socket_valid(sys_env.get('WAYLAND_DISPLAY'), runtime_dir):
            env['WAYLAND_DISPLAY'] = sys_env['WAYLAND_DISPLAY']
            wayland_ok = True
        if not niri_ok and sys_env.get('NIRI_SOCKET') and _is_socket(sys_env['NIRI_SOCKET']):
            env['NIRI_SOCKET'] = sys_env['NIRI_SOCKET']
            niri_ok = True
    runtime = Path(runtime_dir)
    if not wayland_ok and runtime.is_dir():
        candidates = [
            p for p in runtime.glob('wayland-*')
            if not p.name.endswith('.lock') and _is_socket(p)
        ]
        if candidates:
            candidates.sort(key=lambda p: p.stat().st_mtime, reverse=True)
            env['WAYLAND_DISPLAY'] = candidates[0].name
            wayland_ok = True
    if not niri_ok and runtime.is_dir():
        candidates = [p for p in runtime.glob('niri.*.sock') if _is_socket(p)]
        if candidates:
            candidates.sort(key=lambda p: p.stat().st_mtime, reverse=True)
            env['NIRI_SOCKET'] = str(candidates[0])
            niri_ok = True
    for var in ('WAYLAND_DISPLAY', 'NIRI_SOCKET', 'DISPLAY', 'XDG_CURRENT_DESKTOP', 'XDG_SESSION_TYPE'):
        if env.get(var):
            os.environ[var] = env[var]
    return env


def copy_to_clipboard(text, attempts=3):
    """Copy text to Wayland clipboard via stdin without blocking on wl-copy's daemon or leaking text in errors."""
    payload = text.encode('utf-8')
    last_error = 'unknown error'
    for attempt in range(attempts):
        env = wayland_env(refresh=attempt > 0)
        try:
            with tempfile.TemporaryFile() as err_file:
                proc = subprocess.Popen(
                    ['wl-copy'],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.DEVNULL,
                    stderr=err_file,
                    env=env,
                )
                try:
                    proc.stdin.write(payload)
                except BrokenPipeError:
                    pass
                finally:
                    try:
                        proc.stdin.close()
                    except OSError:
                        pass
                try:
                    rc = proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    last_error = 'timeout waiting for wl-copy'
                    rc = -1
                if rc == 0:
                    return
                err_file.seek(0)
                stderr_text = err_file.read(256).decode('utf-8', 'replace').strip()
                last_error = f'exit {rc}' + (f': {stderr_text}' if stderr_text else '')
        except OSError as exc:
            last_error = str(exc)
        if attempt + 1 < attempts:
            time.sleep(0.15 * (attempt + 1))
    raise RuntimeError(f'wl-copy не смог обновить буфер обмена ({last_error})')


def focused_window():
    for refresh in (False, True):
        try:
            return json.loads(
                subprocess.check_output(
                    ['niri', 'msg', '-j', 'focused-window'],
                    text=True,
                    stderr=subprocess.DEVNULL,
                    env=wayland_env(refresh=refresh),
                    timeout=3,
                )
            )
        except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired, ValueError):
            if refresh:
                return None
    return None


def paste(window):
    from evdev import UInput, ecodes as e
    terminal = (window.get('app_id') or '').lower() in TERMINAL_APP_IDS
    keys = [e.KEY_LEFTCTRL] + ([e.KEY_LEFTSHIFT] if terminal else []) + [e.KEY_V]
    with UInput({e.EV_KEY: keys}, name='Velo paste') as device:
        time.sleep(0.15)
        for code in keys:
            device.write(e.EV_KEY, code, 1)
            device.syn()
        for code in reversed(keys):
            device.write(e.EV_KEY, code, 0)
            device.syn()
        # Allow compositor/libinput to process release before destroying uinput device.
        time.sleep(0.05)

def key():
    # Non-empty sentinels allow the normal pipeline when PlusVibe or local STT is active.
    # providers.request never sends these sentinels to a server.
    if os.environ.get('VELO_PROVIDER') == 'local':
        return 'local-only'
    return (
        providers.key('openrouter')
        or ('plusvibe-only' if providers.key('plusvibe') else '')
        or ('local-only' if providers.local_stt_info() else '')
    )


def transcribe(audio, api_key, language=None, return_usage=False):
    def build(provider):
        if provider == 'openrouter':
            model = MODEL
        elif provider == 'local':
            model = providers.local_model()
        else:
            model = os.environ.get('VELO_PLUSVIBE_STT_MODEL', 'whisper-large-v3-turbo')
        boundary = '----voice-' + uuid.uuid4().hex
        chunks = []
        def field(name, data, filename=None):
            disposition = f'Content-Disposition: form-data; name="{name}"'
            if filename:
                disposition += f'; filename="{filename}"\r\nContent-Type: audio/wav'
            chunks.append(f'--{boundary}\r\n{disposition}\r\n\r\n'.encode() + data + b'\r\n')
        field('model', model.encode())
        if language:
            field('language', language.encode())
        field('file', audio.read_bytes(), 'recording.wav')
        chunks.append(f'--{boundary}--\r\n'.encode())
        return b''.join(chunks), 'multipart/form-data; boundary=' + boundary, model
    result = providers.request('/audio/transcriptions', build, api_key)
    text = result['text'].strip()
    return (text, result.get('usage', {})) if return_usage else text

def record():
    recorder = None
    stopping = False
    stopped_at = None
    def stop(signum, frame):
        nonlocal stopping, stopped_at
        if stopped_at is None:
            stopped_at = time.monotonic()
        stopping = True
        if recorder and recorder.poll() is None:
            recorder.send_signal(signal.SIGINT)
    signal.signal(signal.SIGTERM, stop)
    api_key = key()
    if not api_key:
        notify('Нет ключа OpenRouter. См. README.')
        return 1
    STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(STATE, 0o700)
    pidfile = STATE / 'recording.pid'
    try:
        fd = os.open(pidfile, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        print('Запись уже активна или остался файл состояния:', pidfile, file=sys.stderr)
        return 1
    with os.fdopen(fd, 'w') as f:
        f.write(str(os.getpid()))
    window = focused_window()
    try:
        with tempfile.TemporaryDirectory(prefix='voice-', dir=STATE) as tmp:
            audio = Path(tmp) / 'audio.wav'
            recorder = subprocess.Popen(['pw-record', '--rate', '16000', '--channels', '1', '--format', 's16', str(audio)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            notify('Запись началась. Нажми сочетание ещё раз, чтобы закончить.')
            if stopping:
                recorder.send_signal(signal.SIGINT)
            recorder.wait()
            recorded_at = time.monotonic()
            if not stopping or not audio.exists() or audio.stat().st_size < 1000:
                raise RuntimeError('Запись не получилась или слишком короткая.')
            notify('Распознаю речь…')
            started = time.monotonic()
            text = transcribe(audio, api_key)
            api_done = time.monotonic()
            if not text:
                raise RuntimeError('Сервис вернул пустой текст.')
            copy_to_clipboard(text)
            current = focused_window()
            outcome = 'clipboard'
            if window and current and window.get('id') == current.get('id'):
                try:
                    paste(current)
                    outcome = 'paste_requested'
                    done = time.monotonic()
                    notify(f'Команда вставки отправлена ({time.monotonic() - started:.1f} с).')
                except (OSError, ImportError):
                    done = time.monotonic()
                    notify('Не удалось вставить текст; он в буфере обмена.')
            else:
                done = time.monotonic()
                notify('Фокус изменился: текст сохранён в буфер обмена.')
            with wave.open(str(audio), 'rb') as wav:
                audio_seconds = wav.getnframes() / wav.getframerate()
            metrics = {'model': MODEL, 'audio_seconds': round(audio_seconds, 3),
                       'stop_to_recorded_seconds': round(recorded_at - stopped_at, 3),
                       'api_seconds': round(api_done - started, 3),
                       'post_api_seconds': round(done - api_done, 3),
                       'signal_to_result_seconds': round(done - stopped_at, 3),
                       'outcome': outcome}
            with (STATE / 'timings.jsonl').open('a', encoding='utf-8') as timings:
                timings.write(json.dumps(metrics) + '\n')
            print('Транскрибация завершена.')
    except (OSError, RuntimeError, ValueError, KeyError, urllib.error.URLError, subprocess.CalledProcessError) as exc:
        print(f'Ошибка: {exc}', file=sys.stderr)
        notify('Ошибка записи или распознавания. Смотри журнал.')
        return 1
    finally:
        pidfile.unlink(missing_ok=True)
    return 0

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('action', choices=['toggle', 'record'])
    args = parser.parse_args()
    if args.action == 'record':
        return record()
    pidfile = STATE / 'recording.pid'
    if pidfile.exists():
        try:
            pid = int(pidfile.read_text())
            cmdline = Path(f'/proc/{pid}/cmdline').read_bytes().split(b'\0')
            if not any(Path(os.fsdecode(item)).resolve() == Path(__file__).resolve() for item in cmdline if item and not item.startswith(b'-')):
                raise ProcessLookupError('stale pid')
            os.kill(pid, signal.SIGTERM)
            return 0
        except (ValueError, OSError):
            pidfile.unlink(missing_ok=True)
    STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    log = open(STATE / 'voice.log', 'a', encoding='utf-8')
    subprocess.Popen([sys.executable, str(Path(__file__).resolve()), 'record'], stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
    return 0

if __name__ == '__main__':
    sys.exit(main())
