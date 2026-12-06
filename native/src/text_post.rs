//! Fast local text post-processing, user glossary with mtime caching,
//! and hybrid auto-polish classifier (`text_post.py` parity).

use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

const TERMINAL_PUNCT: &[char] = &['.', '!', '?', '…', ':', '\n'];
const FILLERS: &[&str] = &[
    "короче",
    "типа",
    "грубо говоря",
    "как бы",
    "в принципе",
    "ну то есть",
    "в общем-то",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Glossary {
    /// Sorted by source length descending so multi-word phrases win over single words.
    pub replacements: Vec<(String, String)>,
    pub terms: Vec<String>,
}

struct CacheEntry {
    path: PathBuf,
    mtime: Option<SystemTime>,
    len: u64,
    data: Glossary,
}

fn cache() -> &'static Mutex<Option<CacheEntry>> {
    static CACHE: OnceLock<Mutex<Option<CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn default_glossary_path() -> Option<PathBuf> {
    let config_dir = match env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env::var_os("HOME")?).join(".config"),
    };
    Some(config_dir.join("velo/glossary.json"))
}

/// Load optional user glossary JSON (`~/.config/velo/glossary.json`) with mtime+size caching.
pub fn load_glossary(path: Option<&Path>) -> Glossary {
    let Some(target) = path.map(Path::to_path_buf).or_else(default_glossary_path) else {
        return Glossary::default();
    };
    let Ok(meta) = fs::metadata(&target) else {
        return Glossary::default();
    };
    let mtime = meta.modified().ok();
    let len = meta.len();

    if let Ok(guard) = cache().lock()
        && let Some(entry) = guard.as_ref()
        && entry.path == target
        && entry.mtime == mtime
        && entry.len == len
    {
        return entry.data.clone();
    }

    let data = parse_glossary(&target).unwrap_or_default();
    if let Ok(mut guard) = cache().lock() {
        *guard = Some(CacheEntry {
            path: target,
            mtime,
            len,
            data: data.clone(),
        });
    }
    data
}

/// Save user glossary atomically (`0o600`) and refresh the in-process mtime cache.
pub fn save_glossary(path: Option<&Path>, glossary: &Glossary) -> anyhow::Result<()> {
    let target = path
        .map(Path::to_path_buf)
        .or_else(default_glossary_path)
        .ok_or_else(|| anyhow::anyhow!("Could not resolve glossary path"))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut repl_map = BTreeMap::new();
    for (src, dst) in &glossary.replacements {
        let s = src.trim();
        let d = dst.trim();
        if !s.is_empty() && !d.is_empty() {
            repl_map.insert(s.to_string(), d.to_string());
        }
    }
    let mut seen_terms = HashSet::new();
    let mut clean_terms = Vec::new();
    for term in &glossary.terms {
        let t = term.trim();
        if !t.is_empty() && seen_terms.insert(t.to_lowercase()) {
            clean_terms.push(t.to_string());
        }
    }
    let payload = serde_json::json!({
        "replacements": repl_map,
        "terms": clean_terms,
    });
    crate::sessions::atomic_json(&target, &payload, false)?;
    if let Ok(mut guard) = cache().lock() {
        *guard = None;
    }
    Ok(())
}

fn parse_glossary(path: &Path) -> Option<Glossary> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;

    let mut replacements = Vec::new();
    if let Some(map) = obj.get("replacements").and_then(|v| v.as_object()) {
        for (src, dst) in map {
            let src = src.trim();
            let Some(dst) = dst.as_str().map(str::trim) else {
                continue;
            };
            if !src.is_empty() && !dst.is_empty() {
                replacements.push((src.to_string(), dst.to_string()));
            }
        }
    }
    // Longest phrases first (by char count, with deterministic tie-breaker).
    replacements.sort_by(|a, b| {
        b.0.chars()
            .count()
            .cmp(&a.0.chars().count())
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut terms = Vec::new();
    if let Some(arr) = obj.get("terms").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(t) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                terms.push(t.to_string());
            }
        }
    }

    Some(Glossary {
        replacements,
        terms,
    })
}

fn is_cyrillic_upper(c: char) -> bool {
    ('А'..='Я').contains(&c) || c == 'Ё'
}

fn is_cyrillic_lower(c: char) -> bool {
    ('а'..='я').contains(&c) || c == 'ё'
}

fn is_cyrillic_letter(c: char) -> bool {
    is_cyrillic_upper(c) || is_cyrillic_lower(c)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn lower_cyrillic_start(chunk: &str) -> String {
    let mut chars = chunk.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if !is_cyrillic_upper(first) {
        return chunk.to_string();
    }
    // Keep all-caps Cyrillic acronyms like РФ, ВТБ, СССР.
    let mut word_len = 0usize;
    let mut all_upper = true;
    for c in chunk.chars() {
        if !is_cyrillic_letter(c) {
            break;
        }
        word_len += 1;
        if !is_cyrillic_upper(c) {
            all_upper = false;
        }
    }
    if word_len >= 2 && all_upper {
        return chunk.to_string();
    }
    let mut out = String::with_capacity(chunk.len());
    for lc in first.to_lowercase() {
        out.push(lc);
    }
    out.push_str(chars.as_str());
    out
}

/// Join transcribed fragments while smoothing spurious capitals at mid-sentence boundaries.
pub fn join_chunks(parts: &[String]) -> String {
    let cleaned: Vec<&str> = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return String::new();
    }
    let mut out = vec![cleaned[0].to_string()];
    for part in &cleaned[1..] {
        let prev = out.last().unwrap();
        let ends_terminal = prev.chars().last().is_some_and(|c| TERMINAL_PUNCT.contains(&c));
        if ends_terminal {
            out.push((*part).to_string());
        } else {
            out.push(lower_cyrillic_start(part));
        }
    }
    out.join(" ")
}

/// Fix missing spaces after sentence punctuation without breaking filenames or version numbers.
pub fn normalize_punctuation(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut spaced = String::with_capacity(text.len() + 8);
    for i in 0..n {
        let c = chars[i];
        spaced.push(c);
        if i + 1 < n {
            let next = chars[i + 1];
            // ([!?])([А-ЯЁA-Z]) -> $1 $2
            if (c == '!' || c == '?') && (is_cyrillic_upper(next) || next.is_ascii_uppercase()) {
                spaced.push(' ');
            } else if c == '.'
                && i > 0
                && is_cyrillic_lower(chars[i - 1])
                && is_cyrillic_upper(next)
                && i + 2 < n
                && is_cyrillic_lower(chars[i + 2])
            {
                // ([а-яё])\.([А-ЯЁ][а-яё]) -> $1. $2
                spaced.push(' ');
            }
        }
    }
    // Collapse consecutive ASCII spaces.
    let mut out = String::with_capacity(spaced.len());
    let mut prev_space = false;
    for c in spaced.chars() {
        if c == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn replace_whole_word_ci(text: &str, needle: &str, replacement: &str) -> String {
    let needle_chars: Vec<char> = needle.to_lowercase().chars().collect();
    if needle_chars.is_empty() {
        return text.to_string();
    }
    let hay: Vec<char> = text.chars().collect();
    let hay_lower: Vec<char> = hay
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let n = hay.len();
    let m = needle_chars.len();
    if m > n {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        let left_ok = i == 0 || !is_word_char(hay[i - 1]);
        let right_ok = i + m == n || (i + m < n && !is_word_char(hay[i + m]));
        if left_ok && right_ok && i + m <= n && hay_lower[i..i + m] == needle_chars[..] {
            out.push_str(replacement);
            i += m;
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

fn contains_whole_word_ci(text: &str, needle: &str) -> bool {
    let needle_chars: Vec<char> = needle.to_lowercase().chars().collect();
    if needle_chars.is_empty() {
        return false;
    }
    let hay: Vec<char> = text.chars().collect();
    let hay_lower: Vec<char> = hay
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let n = hay.len();
    let m = needle_chars.len();
    if m > n {
        return false;
    }
    for i in 0..=n - m {
        let left_ok = i == 0 || !is_word_char(hay[i - 1]);
        let right_ok = i + m == n || !is_word_char(hay[i + m]);
        if left_ok && right_ok && hay_lower[i..i + m] == needle_chars[..] {
            return true;
        }
    }
    false
}

/// Apply case-insensitive whole-word replacements from user glossary (longest phrases first).
pub fn apply_glossary(text: &str, glossary: &Glossary) -> String {
    if text.is_empty() || glossary.replacements.is_empty() {
        return text.to_string();
    }
    let mut current = text.to_string();
    for (src, dst) in &glossary.replacements {
        current = replace_whole_word_ci(&current, src, dst);
    }
    current
}

/// Return deduplicated list of preferred terms for editor prompt hints (up to 60 items).
pub fn glossary_terms(glossary: &Glossary) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    let iter = glossary
        .terms
        .iter()
        .chain(glossary.replacements.iter().map(|(_, dst)| dst));
    for item in iter {
        let key = item.to_lowercase();
        if seen.insert(key) {
            ordered.push(item.clone());
            if ordered.len() >= 60 {
                break;
            }
        }
    }
    ordered
}

/// Run local punctuation normalization and glossary replacements.
pub fn clean(text: &str, glossary: &Glossary) -> String {
    let normalized = normalize_punctuation(text);
    let replaced = apply_glossary(&normalized, glossary);
    normalize_punctuation(&replaced)
}

fn count_words(text: &str) -> usize {
    let mut count = 0;
    let mut in_word = false;
    for c in text.chars() {
        let alnum = is_cyrillic_letter(c) || c.is_ascii_alphanumeric();
        if alnum {
            if !in_word {
                count += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    count
}

fn has_repetition(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut prev_word: Option<(String, usize)> = None;
    let mut i = 0;
    while i < n {
        if is_word_char(chars[i]) {
            let start = i;
            while i < n && is_word_char(chars[i]) {
                i += 1;
            }
            let slice = &chars[start..i];
            let is_alpha_word = slice.len() >= 2
                && slice
                    .iter()
                    .all(|&c| is_cyrillic_letter(c) || c.is_ascii_alphabetic());
            if is_alpha_word {
                let word: String = slice.iter().collect::<String>().to_lowercase();
                if let Some((prev, prev_end)) = &prev_word {
                    let sep = &chars[*prev_end..start];
                    if !sep.is_empty()
                        && sep.iter().all(|c| c.is_whitespace() || *c == ',')
                        && *prev == word
                    {
                        return true;
                    }
                }
                prev_word = Some((word, i));
            } else {
                prev_word = None;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn extract_latin_words(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let start_boundary = i == 0 || !is_word_char(chars[i - 1]);
        if start_boundary && chars[i].is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < n
                && (chars[i].is_ascii_alphanumeric()
                    || chars[i] == '_'
                    || chars[i] == '+'
                    || chars[i] == '-')
            {
                i += 1;
            }
            // Match \b[A-Za-z][A-Za-z0-9_+-]*\b: trailing char must be a word char and followed by non-word.
            while i > start && !is_word_char(chars[i - 1]) {
                i -= 1;
            }
            let end_boundary = i == n || !is_word_char(chars[i]);
            if i > start && end_boundary {
                out.push(chars[start..i].iter().collect());
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Fast heuristic deciding whether cloud LLM polish is worth the latency in `auto` mode.
pub fn needs_polish(text: &str, glossary: &Glossary, word_threshold: usize) -> (bool, &'static str) {
    if text.trim().is_empty() {
        return (false, "empty");
    }
    if count_words(text) >= word_threshold {
        return (true, "long");
    }
    if has_repetition(text) {
        return (true, "repetition");
    }
    let filler_hits = FILLERS
        .iter()
        .filter(|f| contains_whole_word_ci(text, f))
        .count();
    if filler_hits >= 2 {
        return (true, "fillers");
    }
    let mut known_latin = HashSet::new();
    for term in glossary_terms(glossary) {
        for token in extract_latin_words(&term) {
            known_latin.insert(token.to_lowercase());
        }
    }
    for word in extract_latin_words(text) {
        if !known_latin.contains(&word.to_lowercase()) {
            return (true, "unknown_latin");
        }
    }
    (false, "clean_short")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn join_chunks_lowercases_spurious_mid_sentence_capitals() {
        let parts: Vec<String> = [
            "Вопрос по поводу второго пункта: грубо говоря",
            "На каждый запрос анализировать строку.",
            "А ещё работает с",
            "Antigravity CLI и",
            "РФ в целом.",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            join_chunks(&parts),
            "Вопрос по поводу второго пункта: грубо говоря на каждый запрос анализировать строку. \
             А ещё работает с Antigravity CLI и РФ в целом."
        );
    }

    #[test]
    fn normalize_punctuation_fixes_missing_space_without_breaking_filenames() {
        let raw = "Недорого ли это?В рамках ресурсов.Вот файл chunked.py и версия v0.1 и plusvibeapi.ru!";
        assert_eq!(
            normalize_punctuation(raw),
            "Недорого ли это? В рамках ресурсов. Вот файл chunked.py и версия v0.1 и plusvibeapi.ru!"
        );
    }

    #[test]
    fn glossary_replacements_and_terms_with_mtime_cache() {
        let dir = env::temp_dir().join(format!(
            "velo-glossary-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("glossary.json");
        fs::write(
            &path,
            r#"{
                "replacements": {
                    "клод код": "Claude Code",
                    "силай": "CLI",
                    "AntiGravity": "Antigravity",
                    "Cillie": "CLI"
                },
                "terms": ["Wayland", "Niri"]
            }"#,
        )
        .unwrap();
        let g = load_glossary(Some(&path));
        let result = clean("Сравни AntiGravity Cillie и клод код силай.", &g);
        assert_eq!(result, "Сравни Antigravity CLI и Claude Code CLI.");
        let terms = glossary_terms(&g);
        assert!(terms.contains(&"Wayland".to_string()));
        assert!(terms.contains(&"Claude Code".to_string()));
        // Updating the file invalidates the cache.
        fs::write(
            &path,
            r#"{"replacements":{"вело":"Velo"},"terms":["Rust"]}"#,
        )
        .unwrap();
        let g2 = load_glossary(Some(&path));
        assert_eq!(clean("Запусти вело.", &g2), "Запусти Velo.");

        // Round-trip save_glossary + reload.
        let mut g3 = g2;
        g3.replacements.push(("на раст".into(), "на Rust".into()));
        g3.terms.push("PipeWire".into());
        save_glossary(Some(&path), &g3).unwrap();
        let g4 = load_glossary(Some(&path));
        assert_eq!(clean("Переписали на раст.", &g4), "Переписали на Rust.");
        assert!(g4.terms.contains(&"PipeWire".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn needs_polish_auto_classifier_matches_python_parity() {
        let glossary = Glossary {
            replacements: vec![("силай".into(), "CLI".into())],
            terms: vec!["Antigravity".into(), "CLI".into(), "Wayland".into()],
        };
        assert_eq!(
            needs_polish("Давай посмотрим, сколько памяти это занимает.", &glossary, 20),
            (false, "clean_short")
        );
        assert_eq!(
            needs_polish("Перезапусти Antigravity CLI на Wayland.", &glossary, 20),
            (false, "clean_short")
        );
        assert_eq!(
            needs_polish("Сравни Clode Cot и Seli.", &glossary, 20),
            (true, "unknown_latin")
        );
        assert_eq!(
            needs_polish("При каждом при при каждом запуске.", &glossary, 20),
            (true, "repetition")
        );
        assert_eq!(
            needs_polish("Ну короче это типа работает.", &glossary, 20),
            (true, "fillers")
        );
        let long_text = vec!["слово"; 20].join(" ");
        assert_eq!(needs_polish(&long_text, &glossary, 20), (true, "long"));
    }
}
