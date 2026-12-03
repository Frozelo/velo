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
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


if __name__ == '__main__':
    unittest.main()
