"""Fast local text post-processing, user glossary, and hybrid auto-polish classifier."""
import json
import os
from pathlib import Path
import re

CONFIG_DIR = Path(os.environ.get('XDG_CONFIG_HOME', Path.home() / '.config')) / 'velo'
GLOSSARY_PATH = CONFIG_DIR / 'glossary.json'

_GLOSSARY_CACHE = {'path': None, 'stat': None, 'data': {'replacements': {}, 'terms': []}}

_TERMINAL_PUNCT = ('.', '!', '?', '…', ':', '\n')
_FILLERS = (
    'короче',
    'типа',
    'грубо говоря',
    'как бы',
    'в принципе',
    'ну то есть',
    'в общем-то',
)
_RE_MISSING_SPACE_Q = re.compile(r'([!?])([А-ЯЁA-Z])')
_RE_MISSING_SPACE_DOT = re.compile(r'([а-яё])\.([А-ЯЁ][а-яё])')
_RE_MULTI_SPACE = re.compile(r' {2,}')
_RE_REPETITION = re.compile(r'\b([а-яёa-z]{2,})\b(?:[\s,]+\1\b)', re.IGNORECASE)
_RE_LATIN_WORD = re.compile(r'\b[A-Za-z][A-Za-z0-9_+-]*\b')
_RE_WORDS = re.compile(r'[А-ЯЁа-яёA-Za-z0-9]+')


def _lower_cyrillic_start(chunk):
    """Lowercase the first letter of a continuation chunk when it looks like a sentence-start artifact."""
    if not chunk:
        return chunk
    first = chunk[0]
    if not ('А' <= first <= 'Я' or first == 'Ё'):
        return chunk
    # Keep all-caps Cyrillic acronyms like РФ, ВТБ, СССР.
    m = re.match(r'[А-ЯЁа-яё]+', chunk)
    word = m.group(0) if m else first
    if len(word) >= 2 and word.isupper():
        return chunk
    return first.lower() + chunk[1:]


def join_chunks(parts):
    """Join transcribed fragments while smoothing spurious capitals at mid-sentence boundaries."""
    cleaned = [p.strip() for p in parts if isinstance(p, str) and p.strip()]
    if not cleaned:
        return ''
    out = [cleaned[0]]
    for part in cleaned[1:]:
        prev = out[-1]
        if not prev.endswith(_TERMINAL_PUNCT):
            part = _lower_cyrillic_start(part)
        out.append(part)
    return ' '.join(out)


def normalize_punctuation(text):
    """Fix missing spaces after sentence punctuation without breaking filenames or version numbers."""
    if not text:
        return ''
    text = _RE_MISSING_SPACE_Q.sub(r'\1 \2', text)
    text = _RE_MISSING_SPACE_DOT.sub(r'\1. \2', text)
    text = _RE_MULTI_SPACE.sub(' ', text)
    return text.strip()


def load_glossary(path=None):
    """Load optional user glossary JSON with mtime caching."""
    target = Path(path) if path is not None else GLOSSARY_PATH
    try:
        st = target.stat()
        key = (st.st_mtime_ns, st.st_size)
    except OSError:
        return {'replacements': {}, 'terms': []}
    if _GLOSSARY_CACHE['path'] == target and _GLOSSARY_CACHE['stat'] == key:
        return _GLOSSARY_CACHE['data']
    try:
        raw = json.loads(target.read_text(encoding='utf-8'))
        replacements = {}
        if isinstance(raw, dict) and isinstance(raw.get('replacements'), dict):
            for src, dst in raw['replacements'].items():
                if isinstance(src, str) and isinstance(dst, str) and src.strip() and dst.strip():
                    replacements[src.strip()] = dst.strip()
        terms = []
        if isinstance(raw, dict) and isinstance(raw.get('terms'), list):
            terms = [t.strip() for t in raw['terms'] if isinstance(t, str) and t.strip()]
        data = {'replacements': replacements, 'terms': terms}
    except (OSError, ValueError):
        data = {'replacements': {}, 'terms': []}
    _GLOSSARY_CACHE['path'] = target
    _GLOSSARY_CACHE['stat'] = key
    _GLOSSARY_CACHE['data'] = data
    return data


def apply_glossary(text, glossary=None):
    """Apply case-insensitive whole-word replacements from user glossary."""
    if not text:
        return ''
    data = glossary if glossary is not None else load_glossary()
    replacements = data.get('replacements') or {}
    if not replacements:
        return text
    # Longest phrases first so multi-word terms win over single-word parts.
    for src in sorted(replacements, key=len, reverse=True):
        dst = replacements[src]
        pattern = re.compile(r'(?<!\w)' + re.escape(src) + r'(?!\w)', re.IGNORECASE)
        text = pattern.sub(lambda _: dst, text)
    return text


def glossary_terms(glossary=None):
    """Return deduplicated list of preferred terms for editor prompt hints."""
    data = glossary if glossary is not None else load_glossary()
    seen = set()
    ordered = []
    for item in list(data.get('terms') or []) + list((data.get('replacements') or {}).values()):
        key = item.lower()
        if key not in seen:
            seen.add(key)
            ordered.append(item)
    return ordered[:60]


def clean(text, glossary=None):
    """Run local punctuation normalization and glossary replacements."""
    return normalize_punctuation(apply_glossary(normalize_punctuation(text), glossary=glossary))


def polish_mode(env_value=None):
    raw = os.environ.get('VELO_POLISH', '1') if env_value is None else env_value
    value = str(raw).strip().lower()
    if value in ('0', 'off', 'false', 'never', 'no'):
        return 'off'
    if value in ('auto', 'hybrid'):
        return 'auto'
    return 'always'


def needs_polish(text, glossary=None, word_threshold=20):
    """Fast heuristic deciding whether cloud LLM polish is worth the latency in auto mode."""
    if not text or not text.strip():
        return False, 'empty'
    words = _RE_WORDS.findall(text)
    if len(words) >= word_threshold:
        return True, 'long'
    if _RE_REPETITION.search(text):
        return True, 'repetition'
    lowered = text.lower()
    filler_hits = sum(1 for f in _FILLERS if re.search(r'(?<!\w)' + re.escape(f) + r'(?!\w)', lowered))
    if filler_hits >= 2:
        return True, 'fillers'
    known_latin = set()
    for term in glossary_terms(glossary):
        for token in _RE_LATIN_WORD.findall(term):
            known_latin.add(token.lower())
    latin_words = _RE_LATIN_WORD.findall(text)
    if any(w.lower() not in known_latin for w in latin_words):
        return True, 'unknown_latin'
    return False, 'clean_short'
