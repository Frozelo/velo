import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
import cost_stats
import polish
import text_post


class TextPostTests(unittest.TestCase):
    def test_join_chunks_lowercases_spurious_mid_sentence_capitals(self):
        parts = [
            'Вопрос по поводу второго пункта: грубо говоря',
            'На каждый запрос анализировать строку.',
            'А ещё работает с',
            'Antigravity CLI и',
            'РФ в целом.',
        ]
        joined = text_post.join_chunks(parts)
        self.assertEqual(
            joined,
            'Вопрос по поводу второго пункта: грубо говоря на каждый запрос анализировать строку. '
            'А ещё работает с Antigravity CLI и РФ в целом.',
        )

    def test_normalize_punctuation_fixes_missing_space_without_breaking_filenames(self):
        raw = 'Недорого ли это?В рамках ресурсов.Вот файл chunked.py и версия v0.1 и plusvibeapi.ru!'
        self.assertEqual(
            text_post.normalize_punctuation(raw),
            'Недорого ли это? В рамках ресурсов. Вот файл chunked.py и версия v0.1 и plusvibeapi.ru!',
        )

    def test_glossary_replacements_and_terms(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'glossary.json'
            path.write_text(json.dumps({
                'replacements': {
                    'клод код': 'Claude Code',
                    'силай': 'CLI',
                    'AntiGravity': 'Antigravity',
                    'Cillie': 'CLI',
                },
                'terms': ['Wayland', 'Niri'],
            }, ensure_ascii=False))
            g = text_post.load_glossary(path)
            result = text_post.clean('Сравни AntiGravity Cillie и клод код силай.', glossary=g)
            self.assertEqual(result, 'Сравни Antigravity CLI и Claude Code CLI.')
            terms = text_post.glossary_terms(g)
            self.assertIn('Wayland', terms)
            self.assertIn('Claude Code', terms)

    def test_needs_polish_auto_classifier(self):
        glossary = {'replacements': {'силай': 'CLI'}, 'terms': ['Antigravity', 'CLI', 'Wayland']}
        # Clean short Russian phrase -> skip LLM
        self.assertEqual(text_post.needs_polish('Давай посмотрим, сколько памяти это занимает.', glossary), (False, 'clean_short'))
        # Known glossary Latin terms in short phrase -> skip LLM
        self.assertEqual(text_post.needs_polish('Перезапусти Antigravity CLI на Wayland.', glossary), (False, 'clean_short'))
        # Unknown/garbled Latin token -> call LLM
        self.assertEqual(text_post.needs_polish('Сравни Clode Cot и Seli.', glossary), (True, 'unknown_latin'))
        # Word repetition -> call LLM
        self.assertEqual(text_post.needs_polish('При каждом при при каждом запуске.', glossary), (True, 'repetition'))
        # Multiple fillers -> call LLM
        self.assertEqual(text_post.needs_polish('Ну короче это типа работает.', glossary), (True, 'fillers'))
        # Long dictation (>= 20 words) -> call LLM
        long_text = ' '.join(['слово'] * 20)
        self.assertEqual(text_post.needs_polish(long_text, glossary), (True, 'long'))

    def test_polish_prompt_includes_glossary_terms(self):
        captured = {}
        glossary = {'replacements': {}, 'terms': ['Antigravity', 'Niri']}
        def fake_req(endpoint, build, api_key, timeout=None):
            data, _, _ = build('openrouter')
            captured['payload'] = json.loads(data)
            return {'choices': [{'message': {'content': 'Ок.'}, 'finish_reason': 'stop'}], 'usage': {'cost': 0.0001}}
        with patch.object(polish.providers, 'request', side_effect=fake_req):
            polish.polish('ок', 'or-key', glossary=glossary)
        sys_prompt = captured['payload']['messages'][0]['content']
        self.assertIn('Antigravity', sys_prompt)
        self.assertIn('Niri', sys_prompt)

    def test_skipped_auto_edit_counts_as_complete_zero_cost(self):
        with tempfile.TemporaryDirectory() as tmp:
            with patch.object(cost_stats, 'DIR', Path(tmp)), patch.object(cost_stats, 'FILE', Path(tmp) / 'costs.jsonl'):
                row = cost_stats.save([{'cost': 0.0}], None, 'skipped_auto', session_id='s1')
        self.assertTrue(row['complete'])
        self.assertEqual(row['edit_usd'], 0.0)


if __name__ == '__main__':
    unittest.main()
