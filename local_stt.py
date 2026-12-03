#!/usr/bin/env python3
"""Local OpenAI-compatible STT HTTP daemon powered by onnx-asr (GigaAM v3 on CPU)."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
import threading
import time
import wave

DEFAULT_HOST = '127.0.0.1'
DEFAULT_PORT = 8765
DEFAULT_MODEL = 'gigaam-v3-e2e-rnnt'
DEFAULT_QUANT = 'int8'
MAX_BODY_BYTES = 32 * 1024 * 1024  # 32 MiB
MAX_SEGMENT_SECONDS = 18.0
MIN_SEGMENT_SECONDS = 10.0

STATE_DIR = Path(os.environ.get('XDG_RUNTIME_DIR', '/tmp')) / f'voice-dictation-{os.getuid()}'
MARKER_PATH = STATE_DIR / 'local-stt.json'


def parse_multipart_file(content_type, body):
    """Extract the uploaded 'file' bytes from a multipart/form-data payload."""
    if not content_type:
        raise ValueError('Missing Content-Type header')
    boundary = None
    for part in content_type.split(';'):
        part = part.strip()
        if part.lower().startswith('boundary='):
            boundary = part.split('=', 1)[1].strip().strip('"')
            break
    if not boundary:
        raise ValueError('Missing multipart boundary')
    delimiter = ('--' + boundary).encode('latin-1')
    sections = body.split(delimiter)
    for section in sections[1:]:
        if section.startswith(b'--'):
            break
        if section.startswith(b'\r\n'):
            section = section[2:]
        elif section.startswith(b'\n'):
            section = section[1:]
        sep = b'\r\n\r\n'
        idx = section.find(sep)
        if idx == -1:
            sep = b'\n\n'
            idx = section.find(sep)
        if idx == -1:
            continue
        raw_headers = section[:idx].decode('utf-8', 'replace')
        payload = section[idx + len(sep):]
        if payload.endswith(b'\r\n'):
            payload = payload[:-2]
        elif payload.endswith(b'\n'):
            payload = payload[:-1]
        if 'name="file"' in raw_headers or "name='file'" in raw_headers:
            return payload
    raise ValueError('No "file" field in multipart payload')


def decode_wav_mono_float32(wav_bytes):
    """Decode a 16-bit PCM WAV buffer into (mono float32 numpy array, sample_rate, duration_seconds)."""
    import numpy as np

    with wave.open(io.BytesIO(wav_bytes), 'rb') as wf:
        channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        rate = wf.getframerate()
        frames = wf.getnframes()
        raw = wf.readframes(frames)
    if sampwidth != 2:
        raise ValueError(f'Unsupported WAV sample width: {sampwidth * 8} bits (expected 16-bit PCM)')
    if rate <= 0 or channels <= 0:
        raise ValueError('Invalid WAV parameters')
    samples = np.frombuffer(raw, dtype='<i2').astype(np.float32) / 32768.0
    if channels > 1:
        usable = (len(samples) // channels) * channels
        samples = samples[:usable].reshape(-1, channels).mean(axis=1)
    duration = len(samples) / float(rate)
    return samples, rate, duration


def split_long_audio(samples, rate, min_sec=MIN_SEGMENT_SECONDS, max_sec=MAX_SEGMENT_SECONDS):
    """Split audio longer than max_sec at the quietest window between min_sec and max_sec."""
    import numpy as np

    max_len = int(max_sec * rate)
    min_len = int(min_sec * rate)
    if len(samples) <= max_len:
        return [samples] if len(samples) else []
    win = max(1, int(0.10 * rate))  # 100 ms energy window
    segments = []
    start = 0
    total = len(samples)
    while start < total:
        remaining = total - start
        if remaining <= max_len:
            segments.append(samples[start:total])
            break
        search_start = start + min_len
        search_end = min(total, start + max_len)
        best_pos = search_end
        best_energy = float('inf')
        for pos in range(search_start, search_end - win + 1, win):
            chunk = samples[pos:pos + win]
            energy = float(np.mean(chunk * chunk))
            if energy < best_energy:
                best_energy = energy
                best_pos = pos + win // 2
        segments.append(samples[start:best_pos])
        start = best_pos
    return segments


class LocalRecognizer:
    def __init__(self, model_name=DEFAULT_MODEL, quantization=DEFAULT_QUANT):
        self.model_name = model_name
        self.quantization = quantization
        self._lock = threading.Lock()
        self._model = None

    def load(self):
        import numpy as np
        import onnx_asr

        t0 = time.monotonic()
        self._model = onnx_asr.load_model(self.model_name, quantization=self.quantization)
        # Warmup once so first live dictation hits full speed immediately.
        self._model.recognize(np.zeros(8000, dtype=np.float32), sample_rate=16000)
        return time.monotonic() - t0

    def transcribe_wav(self, wav_bytes):
        samples, rate, duration = decode_wav_mono_float32(wav_bytes)
        if len(samples) == 0:
            return '', duration, 0.0
        segments = split_long_audio(samples, rate)
        t0 = time.monotonic()
        parts = []
        with self._lock:
            for seg in segments:
                if len(seg) == 0:
                    continue
                piece = self._model.recognize(seg, sample_rate=rate)
                if isinstance(piece, str) and piece.strip():
                    parts.append(piece.strip())
        elapsed = time.monotonic() - t0
        return ' '.join(parts), duration, elapsed


def write_marker(url, model_name, quantization):
    STATE_DIR.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(STATE_DIR, 0o700)
    fd, tmp = tempfile.mkstemp(prefix='local-stt-', dir=STATE_DIR)
    with os.fdopen(fd, 'w', encoding='utf-8') as f:
        json.dump(
            {
                'url': url,
                'pid': os.getpid(),
                'model': model_name,
                'quantization': quantization,
            },
            f,
        )
        f.flush()
        os.fsync(f.fileno())
    os.chmod(tmp, 0o600)
    os.replace(tmp, MARKER_PATH)


def remove_marker():
    try:
        if MARKER_PATH.exists():
            data = json.loads(MARKER_PATH.read_text(encoding='utf-8'))
            if data.get('pid') == os.getpid():
                MARKER_PATH.unlink(missing_ok=True)
    except (OSError, ValueError):
        pass


def make_handler(recognizer):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, format, *args):
            # Keep logs concise and never print transcript text.
            pass

        def _send_json(self, code, payload):
            raw = json.dumps(payload, ensure_ascii=False).encode('utf-8')
            self.send_response(code)
            self.send_header('Content-Type', 'application/json; charset=utf-8')
            self.send_header('Content-Length', str(len(raw)))
            self.send_header('Connection', 'close')
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            path = self.path.split('?', 1)[0]
            if path in ('/health', '/v1/health'):
                self._send_json(
                    200,
                    {
                        'status': 'ok',
                        'model': recognizer.model_name,
                        'quantization': recognizer.quantization,
                    },
                )
                return
            if path in ('/v1/models', '/models'):
                self._send_json(
                    200,
                    {
                        'object': 'list',
                        'data': [{'id': recognizer.model_name, 'object': 'model'}],
                    },
                )
                return
            self._send_json(404, {'error': {'message': 'Not found'}})

        def do_POST(self):
            path = self.path.split('?', 1)[0]
            if path not in ('/v1/audio/transcriptions', '/audio/transcriptions'):
                self._send_json(404, {'error': {'message': 'Not found'}})
                return
            try:
                length = int(self.headers.get('Content-Length', '0'))
            except ValueError:
                self._send_json(400, {'error': {'message': 'Invalid Content-Length'}})
                return
            if length <= 0 or length > MAX_BODY_BYTES:
                self._send_json(413, {'error': {'message': 'Payload size out of bounds'}})
                return
            body = self.rfile.read(length)
            try:
                wav_bytes = parse_multipart_file(self.headers.get('Content-Type', ''), body)
                text, duration, elapsed = recognizer.transcribe_wav(wav_bytes)
            except ValueError as exc:
                self._send_json(400, {'error': {'message': str(exc)}})
                return
            except Exception as exc:
                print(f'Velo local STT error: {type(exc).__name__}: {exc}', file=sys.stderr, flush=True)
                self._send_json(500, {'error': {'message': 'Internal transcription error'}})
                return
            print(
                f'Velo local STT: audio={duration:.2f}s infer={elapsed:.3f}s chars={len(text)}',
                file=sys.stderr,
                flush=True,
            )
            self._send_json(
                200,
                {
                    'text': text,
                    'usage': {
                        'seconds': round(duration, 3),
                        'cost': 0.0,
                        'elapsed_seconds': round(elapsed, 3),
                        'provider': 'local',
                        'model': recognizer.model_name,
                    },
                },
            )

    return Handler


def main():
    os.umask(0o077)
    default_cache = Path(os.environ.get('XDG_DATA_HOME', Path.home() / '.local/share')) / 'velo' / 'local-stt' / 'hf-cache'
    os.environ.setdefault('HF_HOME', str(default_cache))

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--host', default=os.environ.get('VELO_LOCAL_STT_HOST', DEFAULT_HOST))
    parser.add_argument('--port', type=int, default=int(os.environ.get('VELO_LOCAL_STT_PORT', str(DEFAULT_PORT))))
    parser.add_argument('--model', default=os.environ.get('VELO_LOCAL_STT_MODEL', DEFAULT_MODEL))
    parser.add_argument('--quantization', default=os.environ.get('VELO_LOCAL_STT_QUANT', DEFAULT_QUANT))
    parser.add_argument('--transcribe', help='Transcribe a single WAV file and exit')
    args = parser.parse_args()

    if args.host not in ('127.0.0.1', 'localhost', '::1'):
        raise SystemExit('Local STT server only binds to loopback (127.0.0.1 / localhost / ::1)')

    recognizer = LocalRecognizer(model_name=args.model, quantization=args.quantization)
    load_s = recognizer.load()
    print(f'Velo local STT: loaded {args.model} ({args.quantization}) in {load_s:.2f}s', file=sys.stderr, flush=True)

    if args.transcribe:
        text, duration, elapsed = recognizer.transcribe_wav(Path(args.transcribe).read_bytes())
        print(f'[{duration:.2f}s -> {elapsed:.3f}s] {text}')
        return 0

    server = ThreadingHTTPServer((args.host, args.port), make_handler(recognizer))
    server.daemon_threads = True
    url = f'http://{args.host}:{args.port}/v1'

    def handle_signal(signum, frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)
    write_marker(url, args.model, args.quantization)
    print(f'Velo local STT: listening on {url}', file=sys.stderr, flush=True)
    try:
        server.serve_forever(poll_interval=0.25)
    finally:
        remove_marker()
        server.server_close()
    return 0


if __name__ == '__main__':
    sys.exit(main())
