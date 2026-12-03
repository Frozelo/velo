import http.client
import io
import json
import os
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest.mock import patch
import providers
import polish


class RoutingTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.state = patch.object(providers, 'STATE', Path(self.tmp.name))
        self.state.start()
        self.env = patch.dict(os.environ, {'VELO_PROVIDER': 'auto'})
        self.env.start()
        self.keys = patch.object(providers, 'key', return_value='pv-test')
        self.keys.start()

    def tearDown(self):
        self.state.stop()
        self.env.stop()
        self.keys.stop()
        self.tmp.cleanup()

    def build(self, provider):
        return b'{}', 'application/json', provider + '-model'

    def response(self, cost=.01):
        return io.BytesIO(json.dumps({'text': 'ok', 'usage': {'cost': cost}}).encode())

    def test_primary_success_does_not_send_to_fallback(self):
        with patch.object(providers.urllib.request, 'urlopen', return_value=self.response()) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(call.call_count, 1)
            self.assertEqual(result['usage']['provider'], 'openrouter')
            self.assertEqual(result['usage']['cost'], .01)

    def test_network_failure_uses_separate_key_and_circuit(self):
        with patch.object(providers.urllib.request, 'urlopen', side_effect=[urllib.error.URLError('offline'), self.response()]) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(call.call_args_list[0].args[0].get_header('Authorization'), 'Bearer or-test')
            self.assertEqual(call.call_args_list[1].args[0].get_header('Authorization'), 'Bearer pv-test')
            self.assertEqual(result['usage']['provider'], 'plusvibe')
            self.assertNotIn('cost', result['usage'])
            self.assertTrue(result['usage']['prior_attempt_cost_unknown'])
        with patch.object(providers.urllib.request, 'urlopen', return_value=self.response()) as call:
            providers.request('/chat/completions', self.build, 'or-test')
            self.assertTrue(call.call_args.args[0].full_url.startswith(providers.BASES['plusvibe']))
            self.assertEqual(call.call_count, 1)

    def test_auth_error_is_not_silently_hidden(self):
        error = urllib.error.HTTPError('url', 401, 'auth', {}, None)
        with patch.object(providers.urllib.request, 'urlopen', side_effect=error) as call:
            with self.assertRaises(urllib.error.HTTPError):
                providers.request('/chat/completions', self.build, 'or-test')
            self.assertEqual(call.call_count, 1)

    def test_region_denial_uses_fallback(self):
        error = urllib.error.HTTPError('url', 403, 'region', {}, None)
        with patch.object(providers.urllib.request, 'urlopen', side_effect=[error, self.response()]):
            self.assertEqual(providers.request('/chat/completions', self.build, 'or-test')['usage']['provider'], 'plusvibe')

    def test_only_plusvibe_never_sends_sentinel(self):
        with patch.object(providers.urllib.request, 'urlopen', return_value=self.response()) as call:
            providers.request('/chat/completions', self.build, 'plusvibe-only')
            self.assertEqual(call.call_args.args[0].get_header('Authorization'), 'Bearer pv-test')
            self.assertTrue(call.call_args.args[0].full_url.startswith(providers.BASES['plusvibe']))

    def test_forced_primary_does_not_use_secondary(self):
        with patch.dict(os.environ, {'VELO_PROVIDER': 'openrouter'}), patch.object(providers.urllib.request, 'urlopen', side_effect=urllib.error.URLError('offline')) as call:
            with self.assertRaises(urllib.error.URLError):
                providers.request('/chat/completions', self.build, 'or-test')
            self.assertEqual(call.call_count, 1)

    def test_in_flight_402_falls_back_without_blacklisting_primary(self):
        payload = json.dumps({
            'error': {
                'message': 'This request would exceed your available credits given your current in-flight requests.',
                'code': 402,
                'metadata': {'reason': 'in_flight_budget_exhausted'},
            }
        }).encode()
        error = urllib.error.HTTPError('url', 402, 'Payment Required', {'Retry-After': '1'}, io.BytesIO(payload))
        with patch.object(providers.urllib.request, 'urlopen', side_effect=[error, self.response()]) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(result['usage']['provider'], 'plusvibe')
            self.assertEqual(call.call_count, 2)
        self.assertFalse(providers.primary_down())

    def test_regular_402_falls_back_and_marks_primary_down(self):
        payload = json.dumps({'error': {'message': 'Insufficient credits', 'code': 402}}).encode()
        error = urllib.error.HTTPError('url', 402, 'Payment Required', {}, io.BytesIO(payload))
        with patch.object(providers.urllib.request, 'urlopen', side_effect=[error, self.response()]) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(result['usage']['provider'], 'plusvibe')
            self.assertEqual(call.call_count, 2)
        self.assertTrue(providers.primary_down())

    def test_incomplete_read_and_invalid_json_trigger_fallback(self):
        for exc in (http.client.IncompleteRead(b'part'), json.JSONDecodeError('bad', '{', 1)):
            with patch.object(providers.urllib.request, 'urlopen', side_effect=[exc, self.response()]) as call:
                result = providers.request('/audio/transcriptions', self.build, 'or-test')
                self.assertEqual(result['usage']['provider'], 'plusvibe')
                self.assertEqual(call.call_count, 2)
            (Path(self.tmp.name) / 'provider-health.json').unlink(missing_ok=True)

    def test_polish_sets_bounded_max_tokens_and_rejects_truncated_reply(self):
        captured = {}
        def fake_request(endpoint, build, api_key, timeout=None):
            data, _, _ = build('openrouter')
            captured['payload'] = json.loads(data)
            captured['timeout'] = timeout
            return {'choices': [{'message': {'content': 'Готово.'}, 'finish_reason': 'stop'}], 'usage': {'cost': 0.0001}}
        with patch.object(providers, 'request', side_effect=fake_request):
            edited, _, _ = polish.polish('готово', 'or-test')
            self.assertEqual(edited, 'Готово.')
        self.assertEqual(captured['payload']['max_tokens'], 512)
        self.assertEqual(captured['timeout'], 10)
        with patch.object(providers, 'request', return_value={'choices': [{'message': {'content': 'Обрез'}, 'finish_reason': 'length'}]}):
            with self.assertRaises(ValueError):
                polish.polish('длинный текст', 'or-test')

    def test_auto_prefers_running_local_stt_and_falls_back_to_cloud_on_error(self):
        marker = Path(self.tmp.name) / 'local-stt.json'
        marker.write_text(json.dumps({'url': 'http://127.0.0.1:8765/v1', 'pid': os.getpid(), 'model': 'gigaam-v3-e2e-rnnt'}))
        local_resp = io.BytesIO(json.dumps({'text': 'локально', 'usage': {'cost': 0.0, 'model': 'gigaam-v3-e2e-rnnt'}}).encode())
        with patch.object(providers.urllib.request, 'urlopen', return_value=local_resp) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(call.call_count, 1)
            req = call.call_args.args[0]
            self.assertEqual(req.full_url, 'http://127.0.0.1:8765/v1/audio/transcriptions')
            self.assertIsNone(req.get_header('Authorization'))
            self.assertEqual(result['usage']['provider'], 'local')
            self.assertEqual(result['usage']['cost'], 0.0)

        # Chat completions (polish) must skip local STT and go directly to OpenRouter.
        with patch.object(providers.urllib.request, 'urlopen', return_value=self.response()) as call:
            result = providers.request('/chat/completions', self.build, 'or-test')
            self.assertEqual(call.call_count, 1)
            self.assertTrue(call.call_args.args[0].full_url.startswith(providers.BASES['openrouter']))

        # If local daemon drops, auto mode falls back cleanly to OpenRouter without marking OpenRouter down.
        with patch.object(providers.urllib.request, 'urlopen', side_effect=[ConnectionRefusedError('down'), self.response()]) as call:
            result = providers.request('/audio/transcriptions', self.build, 'or-test')
            self.assertEqual(call.call_count, 2)
            self.assertEqual(result['usage']['provider'], 'openrouter')
            self.assertNotIn('prior_attempt_cost_unknown', result['usage'])
        self.assertTrue(providers.local_down())
        self.assertFalse(providers.primary_down())

    def test_forced_local_mode_stays_offline_for_chat(self):
        with patch.dict(os.environ, {'VELO_PROVIDER': 'local'}):
            with self.assertRaises(ValueError):
                providers.request('/chat/completions', self.build, 'local-only')


if __name__ == '__main__':
    unittest.main()
