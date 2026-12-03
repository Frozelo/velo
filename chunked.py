#!/usr/bin/env python3
"""Experimental chunked transcription; run, speak, then press Ctrl+C."""
import concurrent.futures
import contextlib
import io
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time
import wave
import voice
import providers
import polish
import cost_stats
import segmenter as segmenter_mod
import sessions
import text_post
import ui_state as status_ui
from segmenter import Segmenter

RATE = 16000
CHUNK_BYTES = RATE * 2 * 5


def wav_bytes(pcm):
    output = io.BytesIO()
    with wave.open(output, 'wb') as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(RATE)
        wav.writeframes(pcm)
    return output.getvalue()


def send_chunk(pcm, api_key, directory, number, skip_silence=False):
    return sessions.transcribe(Path(directory), pcm, number, api_key, skip_silence=skip_silence)


def _another_recording_active():
    pidfile = voice.STATE / 'recording.pid'
    try:
        pid = int(pidfile.read_text().strip())
    except (OSError, ValueError):
        return False
    if pid == os.getpid():
        return False
    return Path(f'/proc/{pid}').exists()


def _safe_ui_publish(phase, session_name=None):
    if phase != 'recording' and _another_recording_active():
        return
    try:
        status_ui.publish(phase, session_name)
    except OSError as exc:
        print(f'Velo: не удалось обновить состояние панели: {exc}', file=sys.stderr, flush=True)


def _safe_ui_start():
    try:
        status_ui.start()
    except OSError as exc:
        print(f'Velo: не удалось запустить панель состояния: {exc}', file=sys.stderr, flush=True)


def _maybe_cleanup():
    marker = voice.STATE / 'last-cleanup'
    try:
        if marker.exists() and time.time() - marker.stat().st_mtime < 3600:
            return
        sessions.cleanup()
        marker.touch()
    except OSError:
        pass


def main():
    insert = '--insert' in sys.argv[1:]
    if insert:
        voice.STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
        lock_stack = contextlib.ExitStack()
        released = False

        def release_recording():
            nonlocal released
            if released:
                return
            released = True
            pidfile = voice.STATE / 'recording.pid'
            try:
                if pidfile.exists() and pidfile.read_text().strip() == str(os.getpid()):
                    pidfile.unlink(missing_ok=True)
            except OSError:
                pass
            lock_stack.close()

        try:
            lock_stack.enter_context(sessions.lock(voice.STATE, 'recording.lock'))
        except RuntimeError:
            voice.notify('Предыдущая запись ещё идёт.')
            return 1
        try:
            (voice.STATE / 'recording.pid').write_text(str(os.getpid()))
            return run(insert, on_recording_stopped=release_recording)
        finally:
            release_recording()
    return run(insert)


def run(insert, on_recording_stopped=None):
    stopped_at = None
    cancelled = False
    process = None

    def cancel(signum, frame):
        nonlocal cancelled
        cancelled = True
        stop(signum, frame)

    def check_cancel():
        if cancelled:
            raise InterruptedError("Диктовка отменена")

    def stop(signum, frame):
        nonlocal stopped_at
        if stopped_at is None:
            stopped_at = time.monotonic()
            if process is not None and process.poll() is None:
                try:
                    process.send_signal(signal.SIGINT)
                except OSError:
                    pass

    signal.signal(signal.SIGUSR1, cancel)
    signal.signal(signal.SIGINT, stop)
    signal.signal(signal.SIGTERM, stop)
    os.umask(0o077)
    voice.STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(voice.STATE, 0o700)
    window = voice.focused_window() if insert else None
    session = sessions.create()
    process = subprocess.Popen(
        ['pw-record', '--raw', '--rate', str(RATE), '--channels', '1', '--format', 's16', '-'],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    if stopped_at is not None and process.poll() is None:
        try:
            process.send_signal(signal.SIGINT)
        except OSError:
            pass
    if insert:
        _safe_ui_publish('recording', session.name)
        _safe_ui_start()
        voice.notify('Запись началась. Отпусти клавишу, чтобы закончить.')
    else:
        print('Говори. Нажми Ctrl+C, чтобы закончить.', flush=True)
    api_key = voice.key()
    if not api_key:
        if process.poll() is None:
            process.terminate()
            process.wait()
        sessions.discard(session)
        if insert:
            _safe_ui_publish('failed', None)
            voice.notify('Нет ключа OpenRouter.')
        raise SystemExit('Ключ OpenRouter недоступен')
    segmenter = Segmenter()
    boundaries = []
    sessions.write(session / 'boundaries.json', boundaries)
    futures = []
    chunk_meta = []
    audible_chunks = False
    accounted = False
    finished = False
    discarded = False
    try:
        with contextlib.ExitStack() as stack:
            stack.enter_context(sessions.lock(session))
            journal = stack.enter_context((session / 'audio.pcm').open('ab', buffering=0))
            # Send chunks sequentially in the background so OpenRouter never sees
            # overlapping in-flight audio requests that trigger HTTP 402 budget limits.
            pool = stack.enter_context(concurrent.futures.ThreadPoolExecutor(max_workers=1))
            tmp = str(session)
            stdout_fd = process.stdout.fileno()
            escalated_term = False
            escalated_kill = False
            while True:
                ready, _, _ = select.select([stdout_fd], [], [], 0.2)
                if not ready:
                    if stopped_at is not None and process.poll() is None:
                        since_stop = time.monotonic() - stopped_at
                        if since_stop > 3.0 and not escalated_kill:
                            escalated_kill = True
                            process.kill()
                        elif since_stop > 1.5 and not escalated_term:
                            escalated_term = True
                            process.terminate()
                    continue
                data = os.read(stdout_fd, 8192)
                if not data:
                    break
                journal.write(data)
                for pcm in segmenter.feed(data):
                    os.fsync(journal.fileno())
                    boundaries.append((boundaries[-1] if boundaries else 0) + len(pcm))
                    sessions.write(session / 'boundaries.json', boundaries)
                    if not segmenter_mod.is_quiet(pcm):
                        audible_chunks = True
                    chunk_meta.append((len(pcm), segmenter_mod.rms(pcm)))
                    futures.append(pool.submit(send_chunk, pcm, api_key, tmp, len(futures), True))
            process.wait()
            if on_recording_stopped is not None:
                on_recording_stopped()
            os.fsync(journal.fileno())
            sessions.status(session, 'processing')
            if insert:
                _safe_ui_publish('cancelling' if cancelled else 'processing', session.name)
            check_cancel()
            if stopped_at is None:
                raise RuntimeError('Запись прервалась до остановки.')
            tail = segmenter.finish()
            total_bytes = (boundaries[-1] if boundaries else 0) + len(tail)
            tail_quiet = (not tail) or segmenter_mod.is_quiet(tail)
            if insert and not audible_chunks and tail_quiet and (total_bytes < segmenter_mod.MIN_SPEECH_BYTES or not futures):
                if futures:
                    concurrent.futures.wait(futures)
                discarded = True
                stack.close()
                sessions.discard(session)
                _safe_ui_publish('cancelled', None)
                voice.notify('Короткое или тихое нажатие пропущено.')
                return 0
            if tail:
                boundaries.append((boundaries[-1] if boundaries else 0) + len(tail))
                sessions.write(session / 'boundaries.json', boundaries)
                chunk_meta.append((len(tail), segmenter_mod.rms(tail)))
                skip_tail = bool(futures)
                futures.append(pool.submit(send_chunk, tail, api_key, tmp, len(futures), skip_tail))
            if not futures:
                raise RuntimeError('Запись слишком короткая.')
            # Never insert an incomplete transcript when a request fails.
            concurrent.futures.wait(futures)
            check_cancel()
            errors = [future.exception() for future in futures if future.exception() is not None]
            other_errors = [error for error in errors if not isinstance(error, sessions.EmptyTranscriptError)]
            if other_errors:
                raise other_errors[0]
            if errors:
                empty_indices = [i for i, future in enumerate(futures) if isinstance(future.exception(), sessions.EmptyTranscriptError)]
                text = ''
                if (
                    len(futures) > 1
                    and empty_indices == [len(futures) - 1]
                    and chunk_meta[-1][0] < RATE * 2
                    and chunk_meta[-1][1] < segmenter_mod.TAIL_CLICK_RMS_THRESHOLD
                ):
                    parts = [futures[i].result()[0] for i in range(len(futures) - 1)]
                    text = text_post.join_chunks(parts)
                if not text:
                    text = sessions.full_transcript(session, api_key)
            else:
                results = [future.result() for future in futures]
                parts = [result[0] for result in results]
                text = text_post.join_chunks(parts)
            glossary = text_post.load_glossary()
            text = text_post.clean(text, glossary=glossary)
            if not text:
                if insert and not audible_chunks and total_bytes < RATE * 2:
                    discarded = True
                    stack.close()
                    sessions.discard(session)
                    _safe_ui_publish('cancelled', None)
                    voice.notify('Речь не обнаружена — пропущено.')
                    return 0
                raise RuntimeError('Сервис вернул пустой текст.')
            sessions.save_text(session, text)
            elapsed = time.monotonic() - stopped_at
            edit_seconds = None
            edit_status = 'disabled'
            edit_reason = None
            edit_usage = None
            mode_polish = text_post.polish_mode() if insert else 'off'
            run_polish = False
            if mode_polish == 'always':
                run_polish = True
                edit_reason = 'always'
            elif mode_polish == 'auto':
                run_polish, edit_reason = text_post.needs_polish(text, glossary=glossary)
                if not run_polish:
                    edit_status = 'skipped_auto'
            if run_polish:
                try:
                    _safe_ui_publish('editing', session.name)
                    text, edit_seconds, edit_usage = sessions.retry(
                        lambda: polish.polish(text, api_key, glossary=glossary),
                        session / 'attempts-edit.jsonl',
                        max_attempts=1,
                    )
                    sessions.save_text(session, text, 'edited.json')
                    sessions.write(session / 'edit-usage.json', edit_usage)
                    edit_status = 'ok'
                except (OSError, ValueError, KeyError, IndexError, *providers.TRANSPORT_ERRORS) as exc:
                    print(f'Редактура недоступна ({providers.format_error(exc)}): использую исходный текст.', file=sys.stderr, flush=True)
                    edit_status = 'failed'
            check_cancel()
            sessions.finish(session)
            finished = True
            if insert:
                try:
                    sessions.account(session, edit_status)
                    accounted = True
                except OSError as exc:
                    print(f'Не удалось сохранить статистику: {exc}', file=sys.stderr)
            check_cancel()
            if insert:
                with sessions.lock(voice.STATE, 'delivery.lock', blocking=True):
                    check_cancel()
                    voice.copy_to_clipboard(text)
                    current = voice.focused_window()
                    if window and current and window.get('id') == current.get('id'):
                        try:
                            voice.paste(current)
                            voice.notify('Команда вставки отправлена.')
                        except (OSError, ImportError):
                            voice.notify('Не удалось вставить текст; он в буфере обмена.')
                    else:
                        voice.notify('Фокус изменился: текст сохранён в буфер обмена.')
            else:
                print(f'Готово за {elapsed:.2f} с после остановки; частей: {len(futures)}.\n{text}', flush=True)
                print('Текст только показан в терминале, в активное окно не вставлен.')
            if insert:
                _safe_ui_publish('ready', session.name)
            with (voice.STATE / 'chunked-timings.jsonl').open('a', encoding='utf-8') as f:
                f.write(json.dumps({
                    'chunks': len(futures),
                    'segmentation': 'pause-v1',
                    'chunk_seconds': [(end - (boundaries[i - 1] if i else 0)) / (RATE * 2) for i, end in enumerate(boundaries)],
                    'stop_to_text_seconds': round(elapsed, 3),
                    'edit_seconds': round(edit_seconds, 3) if edit_seconds is not None else None,
                    'edit_status': edit_status,
                    'edit_reason': edit_reason,
                    'stop_to_delivery_seconds': round(time.monotonic() - stopped_at, 3),
                }) + '\n')
        _maybe_cleanup()
    except Exception as exc:
        if not discarded:
            if not finished:
                sessions.status(session, 'cancelled' if cancelled else 'failed')
            if insert:
                _safe_ui_publish('cancelled' if cancelled else 'failed', session.name)
            if not accounted:
                try:
                    sessions.account(session, 'failed')
                except OSError:
                    pass
            print(f'Ошибка: {exc}', file=sys.stderr, flush=True)
            if insert:
                voice.notify(f'Запись сохранена для восстановления: {session.name}')
        return 1
    finally:
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    return 0


if __name__ == '__main__':
    sys.exit(main())
