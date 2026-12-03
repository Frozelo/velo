import io
import json
import threading
import unittest
import urllib.request
import uuid
import wave
from http.server import ThreadingHTTPServer
import local_stt


def make_wav(seconds=0.5, rate=16000):
    buf = io.BytesIO()
    with wave.open(buf, 'wb') as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(rate)
        wf.writeframes(b'\x00\x00' * int(seconds * rate))
    return buf.getvalue()


class LocalSttTests(unittest.TestCase):
    def test_parse_multipart_file_extracts_wav_payload(self):
        boundary = '----velo-' + uuid.uuid4().hex
        wav = make_wav(0.1)
        body = (
            f'--{boundary}\r\nContent-Disposition: form-data; name="model"\r\n\r\ngigaam-v3-e2e-rnnt\r\n'
            f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="recording.wav"\r\nContent-Type: audio/wav\r\n\r\n'
        ).encode() + wav + f'\r\n--{boundary}--\r\n'.encode()
        extracted = local_stt.parse_multipart_file(f'multipart/form-data; boundary={boundary}', body)
        self.assertEqual(extracted, wav)

    def test_http_server_health_and_transcription_contract(self):
        class FakeRecognizer:
            model_name = 'gigaam-v3-e2e-rnnt'
            quantization = 'int8'

            def transcribe_wav(self, wav_bytes):
                self.last_len = len(wav_bytes)
                return 'Привет, локальный сервер.', 1.25, 0.12

        rec = FakeRecognizer()
        server = ThreadingHTTPServer(('127.0.0.1', 0), local_stt.make_handler(rec))
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)
        thread.start()
        try:
            with urllib.request.urlopen(f'http://127.0.0.1:{port}/health', timeout=3) as resp:
                health = json.load(resp)
            self.assertEqual(health['status'], 'ok')
            self.assertEqual(health['model'], 'gigaam-v3-e2e-rnnt')

            boundary = '----velo-' + uuid.uuid4().hex
            wav = make_wav(0.2)
            body = (
                f'--{boundary}\r\nContent-Disposition: form-data; name="model"\r\n\r\ngigaam-v3-e2e-rnnt\r\n'
                f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="recording.wav"\r\nContent-Type: audio/wav\r\n\r\n'
            ).encode() + wav + f'\r\n--{boundary}--\r\n'.encode()
            req = urllib.request.Request(
                f'http://127.0.0.1:{port}/v1/audio/transcriptions',
                data=body,
                headers={'Content-Type': f'multipart/form-data; boundary={boundary}'},
            )
            with urllib.request.urlopen(req, timeout=3) as resp:
                data = json.load(resp)
            self.assertEqual(data['text'], 'Привет, локальный сервер.')
            self.assertEqual(data['usage']['provider'], 'local')
            self.assertEqual(data['usage']['cost'], 0.0)
            self.assertEqual(rec.last_len, len(wav))

            unload_req = urllib.request.Request(f'http://127.0.0.1:{port}/unload', data=b'', method='POST')
            with urllib.request.urlopen(unload_req, timeout=3) as resp:
                unloaded = json.load(resp)
            self.assertEqual(unloaded['status'], 'ok')
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_idle_unload_and_lazy_reload(self):
        from unittest.mock import patch

        now = [100.0]
        loads = []

        class FakeModel:
            def recognize(self, seg, sample_rate=16000):
                return 'текст'

        def fake_loader(name, quant):
            loads.append((name, quant))
            return FakeModel()

        rec = local_stt.LocalRecognizer(
            idle_seconds=300,
            clock=lambda: now[0],
            loader=fake_loader,
        )
        self.assertFalse(rec.is_loaded)
        self.assertFalse(rec.unload_if_idle())

        with patch.object(local_stt, 'decode_wav_mono_float32', return_value=([0.0] * 1600, 16000, 0.1)), \
             patch.object(local_stt, 'split_long_audio', return_value=[[0.0] * 1600]):
            text, dur, _ = rec.transcribe_wav(b'wav')
            self.assertEqual(text, 'текст')
            self.assertEqual(dur, 0.1)
            self.assertTrue(rec.is_loaded)
            self.assertEqual(len(loads), 1)

            # Before 300s idle: stays loaded
            now[0] += 299.0
            self.assertFalse(rec.unload_if_idle())
            self.assertTrue(rec.is_loaded)

            # At 300s idle: unloads and frees memory
            now[0] += 2.0
            self.assertTrue(rec.unload_if_idle())
            self.assertFalse(rec.is_loaded)

            # Next transcription reloads automatically
            text2, _, _ = rec.transcribe_wav(b'wav')
            self.assertEqual(text2, 'текст')
            self.assertTrue(rec.is_loaded)
            self.assertEqual(len(loads), 2)


if __name__ == '__main__':
    unittest.main()
