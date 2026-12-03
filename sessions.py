"""Persistent local dictation sessions and resumable fragment processing."""
import contextlib
from segmenter import is_quiet
import fcntl
import json
import os
from pathlib import Path
import shutil
import sys
import time
import urllib.error
import uuid
from datetime import datetime, timezone
import providers
import voice

class EmptyTranscriptError(ValueError):
    pass


ROOT = Path(os.environ.get('XDG_STATE_HOME', Path.home() / '.local/state')) / 'velo' / 'sessions'


def write(path, data):
    temporary = path.with_suffix(path.suffix + '.tmp')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'w') as f:
        json.dump(data, f, ensure_ascii=False)
        f.flush()
        os.fsync(f.fileno())
    os.replace(temporary, path)


def create():
    ROOT.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(ROOT, 0o700)
    path = ROOT / uuid.uuid4().hex
    path.mkdir(mode=0o700)
    write(path / 'session.json', {'created': datetime.now(timezone.utc).isoformat(), 'status': 'recording', 'model': voice.MODEL})
    return path


def resolve(identifier):
    if identifier == 'last':
        paths = sorted(ROOT.glob('*/session.json'), key=lambda p: p.stat().st_mtime)
        if not paths:
            raise ValueError('Нет сохранённых диктовок')
        return paths[-1].parent
    if len(identifier) != 32 or any(c not in '0123456789abcdef' for c in identifier):
        raise ValueError('Неверный идентификатор сессии')
    path = ROOT / identifier
    if not (path / 'session.json').exists():
        raise ValueError('Сессия не найдена')
    return path


@contextlib.contextmanager
def lock(path, name='lock', blocking=False):
    with (path / name).open('a') as f:
        try:
            flags = fcntl.LOCK_EX if blocking else (fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(f, flags)
        except BlockingIOError:
            raise RuntimeError('Эта сессия ещё обрабатывается') from None
        try:
            yield
        finally:
            fcntl.flock(f, fcntl.LOCK_UN)


def status(path, value):
    metadata = json.loads((path / 'session.json').read_text())
    metadata['status'] = value
    write(path / 'session.json', metadata)


def retry(call, attempts_path, max_attempts=3):
    for attempt in range(max_attempts):
        try:
            result = call()
            return result
        except Exception as exc:
            info = providers.inspect_error(exc)
            # Store error class/status/reason only, never a response body or API key.
            entry = {
                'time': time.time(),
                'error': type(exc).__name__,
                'error_kind': info['error_kind'],
                'http_status': info['http_status'],
                'cost_unknown': info['http_status'] is None or info['http_status'] >= 500 or info['http_status'] == 408,
            }
            if info['reason']:
                entry['reason'] = info['reason']
            with attempts_path.open('a') as f:
                f.write(json.dumps(entry) + '\n')
            if isinstance(exc, urllib.error.HTTPError):
                transient = info['in_flight_budget'] or exc.code in (408, 429) or 500 <= exc.code < 600
            else:
                transient = isinstance(exc, providers.TRANSPORT_ERRORS)
            retry_after = info['retry_after']
            delay = (1.0 * (attempt + 1)) if info['in_flight_budget'] else (0.5 * (2 ** attempt))
            if retry_after == 'http-date':
                transient = False
            elif isinstance(retry_after, (int, float)):
                if retry_after > 10:
                    transient = False
                else:
                    delay = max(delay, float(retry_after))
            if not transient or attempt == max_attempts - 1:
                raise
            print(
                f"Velo: повтор запроса ({attempt + 2}/{max_attempts}) через {delay:.1f} с ({providers.format_error(exc)}).",
                file=sys.stderr,
                flush=True,
            )
            time.sleep(delay)


def transcribe(path, pcm, number, api_key, skip_silence=False):
    from chunked import wav_bytes
    target = path / f'chunk-{number:06d}.json'
    if target.exists():
        saved = json.loads(target.read_text())
        return saved['text'], saved['usage']
    if skip_silence and is_quiet(pcm):
        usage = {'skipped_silence': True, 'cost': 0.0}
        write(target, {'text': '', 'usage': usage})
        return '', usage
    audio = path / f'chunk-{number:06d}.wav'
    audio.write_bytes(wav_bytes(pcm))
    text, usage = retry(lambda: voice.transcribe(audio, api_key, language='ru', return_usage=True), path / f'attempts-{number:06d}.jsonl')
    if not text:
        if not is_quiet(pcm):
            write(path / f'empty-{number:06d}.json', {'usage': usage})
            raise EmptyTranscriptError('Пустой ответ распознавания при наличии звука')
    write(target, {'text': text, 'usage': usage})
    audio.unlink(missing_ok=True)
    return text, usage


def discard(path):
    """Remove an empty or trivial session without leaving failed artifacts."""
    shutil.rmtree(path, ignore_errors=True)


def save_text(path, text, name='raw.json'):
    write(path / name, {'text': text})


def finish(path):
    status(path, 'ready')
    for audio in path.glob('*.wav'):
        audio.unlink()
    (path / 'audio.pcm').unlink(missing_ok=True)


def cleanup(hours=24):
    if not ROOT.exists():
        return 0
    count = 0
    for metadata in ROOT.glob('*/session.json'):
        if time.time() - metadata.stat().st_mtime < hours * 3600:
            continue
        try:
            with lock(metadata.parent):
                shutil.rmtree(metadata.parent)
                count += 1
        except (OSError, RuntimeError):
            pass
    return count


def account(path, edit_status):
    import cost_stats
    chunks = [json.loads(p.read_text())['usage'] for p in sorted(path.glob('chunk-*.json'))]
    chunks.extend(json.loads(p.read_text())['usage'] for p in sorted(path.glob('empty-*.json')))
    full = path / 'full-usage.json'
    if full.exists():
        chunks.append(json.loads(full.read_text()))
    usage = path / 'edit-usage.json'
    editor = json.loads(usage.read_text()) if usage.exists() else None
    uncertain = any(path.glob('attempts-*.jsonl'))
    return cost_stats.save(chunks, editor, edit_status, session_id=path.name, uncertain=uncertain)


def full_transcript(path, api_key):
    """Recover context when a fragment returns no words despite audible input."""
    from chunked import wav_bytes
    raw = path / 'raw.json'
    if raw.exists():
        return json.loads(raw.read_text())['text']
    pcm = (path / 'audio.pcm').read_bytes()
    audio = path / 'full.wav'
    audio.write_bytes(wav_bytes(pcm[:len(pcm) // 2 * 2]))
    text, usage = retry(lambda: voice.transcribe(audio, api_key, language='ru', return_usage=True), path / 'attempts-full.jsonl')
    write(path / 'full-usage.json', usage)
    if not text:
        raise EmptyTranscriptError('Не удалось распознать и полную запись; аудио сохранено')
    save_text(path, text)
    return text
