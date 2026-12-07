//! Live dashboard statistics, OpenRouter cost accounting, legacy history unification,
//! daily time series, and systemd service status.

use crate::{local_onnx, sessions};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimingStats {
    pub total_count: usize,
    pub today_count: usize,
    pub week_count: usize,
    pub total_audio_seconds: f64,
    pub today_audio_seconds: f64,
    pub week_audio_seconds: f64,
    pub local_count: usize,
    pub median_delivery_ms: Option<u64>,
    pub auto_skipped_count: usize,
}

impl TimingStats {
    pub fn local_percent(&self) -> f64 {
        if self.total_count == 0 {
            return 0.0;
        }
        (self.local_count as f64 / self.total_count as f64) * 100.0
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttemptCostSummary {
    pub cost_usd: f64,
    pub complete: bool,
    pub openrouter_calls: usize,
    pub plusvibe_calls: usize,
    pub local_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Extract OpenRouter cost, call counts, and token usage from `api_attempts`.
pub fn summarize_attempts(attempts: &[Value]) -> AttemptCostSummary {
    let mut out = AttemptCostSummary {
        complete: true,
        ..Default::default()
    };
    for attempt in attempts {
        let provider = attempt["provider"].as_str().unwrap_or("");
        let model = attempt["model"].as_str().unwrap_or("");
        if attempt["cost_unknown"].as_bool() == Some(true) {
            out.complete = false;
        }
        let Some(usage) = attempt.get("usage").and_then(|u| u.as_object()) else {
            continue;
        };
        if !provider.is_empty() {
            out.provider = Some(provider.to_string());
        }
        if !model.is_empty() {
            out.model = Some(model.to_string());
        }
        if let Some(pt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
            out.prompt_tokens = out.prompt_tokens.saturating_add(pt);
        }
        if let Some(ct) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
            out.completion_tokens = out.completion_tokens.saturating_add(ct);
        }
        match provider {
            "local" => {
                out.local_calls += 1;
            }
            "openrouter" => {
                out.openrouter_calls += 1;
                if let Some(c) = usage
                    .get("cost")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    out.cost_usd += c;
                } else {
                    out.complete = false;
                }
            }
            "plusvibe" => {
                out.plusvibe_calls += 1;
                out.complete = false;
            }
            _ => {
                if let Some(c) = usage
                    .get("cost")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    out.cost_usd += c;
                } else if !provider.is_empty() {
                    out.complete = false;
                }
            }
        }
    }
    out
}

/// Read `edit-report.json` from a session directory and extract its cost/provider summary.
pub fn summarize_edit_report(session: &Path) -> Option<AttemptCostSummary> {
    let report = sessions::read_json(&session.join("edit-report.json")).ok()?;
    let attempts = report["api_attempts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut summary = summarize_attempts(attempts);
    if summary.provider.is_none()
        && let Some(p) = report["provider"].as_str().filter(|s| !s.is_empty())
    {
        summary.provider = Some(p.to_string());
    }
    if summary.model.is_none()
        && let Some(m) = report["model"].as_str().filter(|s| !s.is_empty())
    {
        summary.model = Some(m.to_string());
    }
    Some(summary)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsPeriod {
    Days7,
    Days30,
    AllTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteKind {
    /// Local STT + no cloud LLM editing (0 API calls)
    LocalOnly,
    /// Local STT + cloud LLM editing
    LocalSttApiEdit,
    /// Cloud STT (+ optional cloud LLM editing)
    CloudStt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordSource {
    Native,
    Legacy,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DictationRecord {
    pub ts: u64,
    pub source: RecordSource,
    pub session_id: Option<String>,
    pub stt_provider: String,
    pub stt_model: String,
    pub stt_is_local: bool,
    pub stt_cost_usd: f64,
    pub stt_cost_complete: bool,
    pub edit_status: String,
    pub edit_provider: Option<String>,
    pub edit_model: Option<String>,
    pub edit_cost_usd: f64,
    pub edit_cost_complete: bool,
    pub edit_prompt_tokens: u64,
    pub edit_completion_tokens: u64,
    pub audio_seconds: Option<f64>,
    pub delivery_ms: Option<u64>,
}

impl DictationRecord {
    pub fn total_cost_usd(&self) -> f64 {
        self.stt_cost_usd + self.edit_cost_usd
    }

    pub fn cost_complete(&self) -> bool {
        self.stt_cost_complete && self.edit_cost_complete
    }

    pub fn used_api_edit(&self) -> bool {
        self.edit_status == "ok" || self.edit_cost_usd > 0.0 || self.edit_provider.is_some()
    }

    pub fn route(&self) -> RouteKind {
        if !self.stt_is_local {
            RouteKind::CloudStt
        } else if self.used_api_edit() {
            RouteKind::LocalSttApiEdit
        } else {
            RouteKind::LocalOnly
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayBucket {
    pub day_num: i64,
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub label: String,
    pub total_count: usize,
    pub local_only_count: usize,
    pub hybrid_count: usize,
    pub cloud_stt_count: usize,
    pub stt_cost_usd: f64,
    pub edit_cost_usd: f64,
    pub unknown_cost_count: usize,
    pub audio_seconds: f64,
}

impl DayBucket {
    pub fn total_cost_usd(&self) -> f64 {
        self.stt_cost_usd + self.edit_cost_usd
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BreakdownRow {
    pub label: String,
    pub count: usize,
    pub cost_usd: f64,
    pub unknown_cost_count: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeriodSummary {
    pub total_count: usize,
    pub local_only_count: usize,
    pub hybrid_count: usize,
    pub cloud_stt_count: usize,
    pub local_stt_count: usize,
    pub api_stt_count: usize,
    pub api_edit_count: usize,
    pub auto_skipped_count: usize,
    pub total_audio_seconds: f64,
    pub audio_entries_count: usize,
    pub stt_cost_usd: f64,
    pub edit_cost_usd: f64,
    pub total_cost_usd: f64,
    pub unknown_cost_count: usize,
    pub edit_prompt_tokens: u64,
    pub edit_completion_tokens: u64,
    pub native_count: usize,
    pub legacy_count: usize,
    pub median_delivery_ms: Option<u64>,
    pub stt_breakdown: Vec<BreakdownRow>,
    pub edit_breakdown: Vec<BreakdownRow>,
    pub days: Vec<DayBucket>,
}

impl PeriodSummary {
    pub fn api_involved_count(&self) -> usize {
        self.hybrid_count + self.cloud_stt_count
    }

    pub fn local_only_percent(&self) -> f64 {
        if self.total_count == 0 {
            0.0
        } else {
            (self.local_only_count as f64 / self.total_count as f64) * 100.0
        }
    }

    pub fn api_involved_percent(&self) -> f64 {
        if self.total_count == 0 {
            0.0
        } else {
            (self.api_involved_count() as f64 / self.total_count as f64) * 100.0
        }
    }

    pub fn local_stt_percent(&self) -> f64 {
        if self.total_count == 0 {
            0.0
        } else {
            (self.local_stt_count as f64 / self.total_count as f64) * 100.0
        }
    }
}

pub fn timings_path() -> Option<PathBuf> {
    sessions::root()
        .ok()
        .and_then(|r| r.parent().map(|p| p.join("timings.jsonl")))
}

pub fn legacy_costs_path() -> Option<PathBuf> {
    let state = match env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME")?).join(".local/state"),
    };
    Some(state.join("velo/costs.jsonl"))
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_timings() -> TimingStats {
    let Some(path) = timings_path() else {
        return TimingStats::default();
    };
    load_timings_from(&path, now_unix_secs())
}

pub fn load_timings_from(path: &Path, now_unix_secs: u64) -> TimingStats {
    let Ok(content) = fs::read_to_string(path) else {
        return TimingStats::default();
    };
    let day_cutoff = now_unix_secs.saturating_sub(24 * 3600);
    let week_cutoff = now_unix_secs.saturating_sub(7 * 24 * 3600);

    let mut stats = TimingStats::default();
    let mut delivery_ms: Vec<u64> = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        stats.total_count += 1;
        let audio = row["audio_seconds"].as_f64().unwrap_or(0.0).max(0.0);
        stats.total_audio_seconds += audio;
        let ts = row["ts"].as_u64().unwrap_or(0);
        if ts >= day_cutoff {
            stats.today_count += 1;
            stats.today_audio_seconds += audio;
        }
        if ts >= week_cutoff {
            stats.week_count += 1;
            stats.week_audio_seconds += audio;
        }
        if row["provider"].as_str() == Some("local") {
            stats.local_count += 1;
        }
        if row["edit_status"].as_str() == Some("skipped_auto") {
            stats.auto_skipped_count += 1;
        }
        if let Some(secs) = row["stop_to_delivery_seconds"].as_f64()
            && secs >= 0.0
            && secs < 60.0
        {
            delivery_ms.push((secs * 1000.0).round() as u64);
        }
    }

    if !delivery_ms.is_empty() {
        delivery_ms.sort_unstable();
        stats.median_delivery_ms = Some(delivery_ms[delivery_ms.len() / 2]);
    }
    stats
}

// ---------------------------------------------------------------------------
// Date / timezone helpers (pure Rust + libc::localtime_r, no GTK dependency)
// ---------------------------------------------------------------------------

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> (Y, M, D).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Howard Hinnant's days-from-civil algorithm: (Y, M, D) -> days since 1970-01-01.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Convert Unix seconds to local `(day_num, year, month, day)`.
fn local_calendar_day(ts: u64) -> (i64, i32, u32, u32) {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok {
        let year = tm.tm_year + 1900;
        let month = (tm.tm_mon + 1) as u32;
        let day = tm.tm_mday as u32;
        return (days_from_civil(year, month, day), year, month, day);
    }
    let day_num = (ts / 86_400) as i64;
    let (year, month, day) = civil_from_days(day_num);
    (day_num, year, month, day)
}

/// Parse ISO-8601 / RFC-3339 timestamp like `2026-11-12T12:46:15.046717+00:00` or `...Z` into Unix seconds.
pub fn parse_iso8601_unix(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|c| c.is_ascii_digit())
            .count();
        rest = &after_dot[frac_len..];
    }
    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 5 {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let body = &rest[1..];
        let (oh, om) = if body.len() >= 5 && body.as_bytes()[2] == b':' {
            (body[0..2].parse::<i64>().ok()?, body[3..5].parse::<i64>().ok()?)
        } else if body.len() >= 4 {
            (body[0..2].parse::<i64>().ok()?, body[2..4].parse::<i64>().ok()?)
        } else {
            return None;
        };
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let unix = days * 86_400 + hour * 3600 + min * 60 + sec - offset_secs;
    u64::try_from(unix).ok()
}

// ---------------------------------------------------------------------------
// Unified history loader (`timings.jsonl` + on-disk session backfill + legacy `costs.jsonl`)
// ---------------------------------------------------------------------------

struct SessionCostBackfill {
    id: String,
    start_secs: u64,
    stt: Option<AttemptCostSummary>,
    edit: Option<AttemptCostSummary>,
    used: bool,
}

fn load_session_backfills(sessions_root: &Path) -> Vec<SessionCostBackfill> {
    let Ok(entries) = fs::read_dir(sessions_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(nanos) = id.parse::<u128>() else {
            continue;
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let stt = sessions::read_json(&path.join("report.json"))
            .ok()
            .and_then(|r| {
                r["api_attempts"]
                    .as_array()
                    .map(|arr| summarize_attempts(arr))
            });
        let edit = summarize_edit_report(&path);
        if stt.is_some() || edit.is_some() {
            out.push(SessionCostBackfill {
                id,
                start_secs: (nanos / 1_000_000_000) as u64,
                stt,
                edit,
                used: false,
            });
        }
    }
    out
}

fn parse_native_timings(path: &Path, sessions_root: Option<&Path>) -> Vec<DictationRecord> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut backfills = sessions_root
        .map(load_session_backfills)
        .unwrap_or_default();

    let mut records = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = row["ts"].as_u64().unwrap_or(0);
        if ts == 0 {
            continue;
        }
        let session_id = row["session_id"].as_str().map(str::to_string);
        let stt_provider = row["provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let stt_model = row["model"].as_str().unwrap_or("").to_string();
        let stt_is_local = stt_provider == "local";
        let audio_seconds = row["audio_seconds"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0);
        let delivery_ms = row["stop_to_delivery_seconds"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 60.0)
            .map(|s| (s * 1000.0).round() as u64);
        let edit_status = row["edit_status"]
            .as_str()
            .unwrap_or("unknown")
            .to_string();

        let has_explicit_stt_cost = row.get("stt_cost_usd").and_then(|v| v.as_f64()).is_some();
        let has_explicit_edit_cost = row.get("edit_cost_usd").and_then(|v| v.as_f64()).is_some();

        let mut stt_cost_usd = row["stt_cost_usd"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let mut stt_cost_complete = row["stt_cost_complete"]
            .as_bool()
            .unwrap_or(stt_is_local);

        let mut edit_provider = row["edit_provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut edit_model = row["edit_model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut edit_cost_usd = row["edit_cost_usd"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let mut edit_cost_complete = row["edit_cost_complete"].as_bool().unwrap_or_else(|| {
            matches!(edit_status.as_str(), "skipped_auto" | "disabled")
        });
        let mut edit_prompt_tokens = row["edit_prompt_tokens"].as_u64().unwrap_or(0);
        let mut edit_completion_tokens = row["edit_completion_tokens"].as_u64().unwrap_or(0);

        // Backfill missing cost metadata for recent sessions still present on disk.
        if (!has_explicit_stt_cost || !has_explicit_edit_cost) && !backfills.is_empty() {
            let max_delta = audio_seconds.unwrap_or(0.0).ceil() as u64 + 35;
            let matched = backfills.iter_mut().find(|bf| {
                if bf.used {
                    return false;
                }
                if let Some(sid) = session_id.as_deref() {
                    return bf.id == sid;
                }
                ts >= bf.start_secs && ts.saturating_sub(bf.start_secs) <= max_delta
            });
            if let Some(bf) = matched {
                bf.used = true;
                if !has_explicit_stt_cost
                    && let Some(stt) = &bf.stt
                {
                    stt_cost_usd = stt.cost_usd;
                    stt_cost_complete = stt.complete;
                }
                if !has_explicit_edit_cost
                    && let Some(edit) = &bf.edit
                {
                    edit_cost_usd = edit.cost_usd;
                    edit_cost_complete = edit.complete;
                    edit_prompt_tokens = edit.prompt_tokens;
                    edit_completion_tokens = edit.completion_tokens;
                    if edit_provider.is_none() {
                        edit_provider = edit.provider.clone();
                    }
                    if edit_model.is_none() {
                        edit_model = edit.model.clone();
                    }
                }
            }
        }

        // If cloud edit ran on an older entry whose session was already cleaned up, keep provider informative.
        if edit_status == "ok" && edit_provider.is_none() {
            edit_provider = Some("api".to_string());
        }

        records.push(DictationRecord {
            ts,
            source: RecordSource::Native,
            session_id,
            stt_provider,
            stt_model,
            stt_is_local,
            stt_cost_usd,
            stt_cost_complete,
            edit_status,
            edit_provider,
            edit_model,
            edit_cost_usd,
            edit_cost_complete,
            edit_prompt_tokens,
            edit_completion_tokens,
            audio_seconds,
            delivery_ms,
        });
    }
    records
}

fn parse_legacy_costs(path: &Path) -> Vec<DictationRecord> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut raw_rows: Vec<Value> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(row) = serde_json::from_str::<Value>(trimmed) {
            raw_rows.push(row);
        }
    }
    // Deduplicate by session_id (last row wins, matching cost_stats.py).
    let mut last_idx_by_key: HashMap<String, usize> = HashMap::new();
    for (idx, row) in raw_rows.iter().enumerate() {
        let key = row["session_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("row-{idx}"));
        last_idx_by_key.insert(key, idx);
    }
    let mut unique_indices: Vec<usize> = last_idx_by_key.into_values().collect();
    unique_indices.sort_unstable();

    let mut records = Vec::with_capacity(unique_indices.len());
    for idx in unique_indices {
        let row = &raw_rows[idx];
        let Some(ts) = row["time"].as_str().and_then(parse_iso8601_unix) else {
            continue;
        };
        let session_id = row["session_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let speech_usd = row["speech_usd"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let edit_usd_opt = row["edit_usd"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0);
        let complete = row["complete"].as_bool().unwrap_or(false);
        let edit_status = row["edit_status"]
            .as_str()
            .unwrap_or("unknown")
            .to_string();

        let (stt_provider, stt_is_local, stt_cost_complete) = if speech_usd > 0.0 {
            ("openrouter".to_string(), false, complete || edit_usd_opt.is_none())
        } else if complete {
            ("local".to_string(), true, true)
        } else {
            ("api_legacy".to_string(), false, false)
        };

        let edit_cost_usd = edit_usd_opt.unwrap_or(0.0);
        let edit_cost_complete = if edit_usd_opt.is_some() {
            true
        } else {
            matches!(edit_status.as_str(), "skipped_auto" | "disabled")
        };
        let edit_provider = if edit_cost_usd > 0.0 {
            Some("openrouter".to_string())
        } else if edit_status == "ok" {
            Some("api_legacy".to_string())
        } else {
            None
        };

        records.push(DictationRecord {
            ts,
            source: RecordSource::Legacy,
            session_id,
            stt_provider,
            stt_model: String::new(),
            stt_is_local,
            stt_cost_usd: speech_usd,
            stt_cost_complete,
            edit_status,
            edit_provider,
            edit_model: None,
            edit_cost_usd,
            edit_cost_complete,
            edit_prompt_tokens: 0,
            edit_completion_tokens: 0,
            audio_seconds: None,
            delivery_ms: None,
        });
    }
    records
}

pub fn load_all_records() -> Vec<DictationRecord> {
    let timings = timings_path();
    let sessions_dir = sessions::root().ok();
    let legacy = legacy_costs_path();
    load_all_records_from(
        timings.as_deref(),
        sessions_dir.as_deref(),
        legacy.as_deref(),
    )
}

pub fn load_all_records_from(
    timings_path: Option<&Path>,
    sessions_root: Option<&Path>,
    legacy_costs_path: Option<&Path>,
) -> Vec<DictationRecord> {
    let mut records = Vec::new();
    if let Some(p) = legacy_costs_path {
        records.extend(parse_legacy_costs(p));
    }
    if let Some(p) = timings_path {
        records.extend(parse_native_timings(p, sessions_root));
    }
    records.sort_by_key(|r| r.ts);
    records
}

fn friendly_stt_label(rec: &DictationRecord) -> String {
    match rec.stt_provider.as_str() {
        "local" => {
            if rec.stt_model.is_empty() {
                "Локально (GigaAM v3)".to_string()
            } else {
                format!("Локально · {}", rec.stt_model)
            }
        }
        "openrouter" => {
            if rec.stt_model.is_empty() {
                "OpenRouter STT (архив)".to_string()
            } else {
                format!("OpenRouter · {}", rec.stt_model)
            }
        }
        "plusvibe" => {
            if rec.stt_model.is_empty() {
                "PlusVibe STT".to_string()
            } else {
                format!("PlusVibe · {}", rec.stt_model)
            }
        }
        "api_legacy" => "Облачный API (без цены, архив)".to_string(),
        other => other.to_string(),
    }
}

fn friendly_edit_label(rec: &DictationRecord) -> String {
    if rec.edit_status == "skipped_auto" {
        return "Пропущена (авто)".to_string();
    }
    if rec.edit_status == "disabled" {
        return "Отключена".to_string();
    }
    if let Some(prov) = rec.edit_provider.as_deref() {
        let model_suffix = rec
            .edit_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|m| format!(" · {m}"))
            .unwrap_or_default();
        return match prov {
            "openrouter" => format!("OpenRouter LLM{model_suffix}"),
            "plusvibe" => format!("PlusVibe LLM{model_suffix}"),
            "api_legacy" | "api" => "Облачный LLM (без цены)".to_string(),
            other => format!("{other}{model_suffix}"),
        };
    }
    if rec.edit_status == "failed" {
        return "Ошибка редактуры".to_string();
    }
    "Без редактуры".to_string()
}

pub fn summarize_period(
    records: &[DictationRecord],
    period: StatsPeriod,
    now_secs: u64,
) -> PeriodSummary {
    let (today_num, _, _, _) = local_calendar_day(now_secs);
    let min_day_num = match period {
        StatsPeriod::Days7 => Some(today_num - 6),
        StatsPeriod::Days30 => Some(today_num - 29),
        StatsPeriod::AllTime => None,
    };

    let mut summary = PeriodSummary::default();
    let mut delivery_ms: Vec<u64> = Vec::new();
    let mut day_map: BTreeMap<i64, DayBucket> = BTreeMap::new();
    let mut stt_map: BTreeMap<String, BreakdownRow> = BTreeMap::new();
    let mut edit_map: BTreeMap<String, BreakdownRow> = BTreeMap::new();

    for rec in records {
        let (day_num, year, month, day) = local_calendar_day(rec.ts);
        if let Some(min_day) = min_day_num
            && day_num < min_day
        {
            continue;
        }
        summary.total_count += 1;
        match rec.source {
            RecordSource::Native => summary.native_count += 1,
            RecordSource::Legacy => summary.legacy_count += 1,
        }
        if rec.stt_is_local {
            summary.local_stt_count += 1;
        } else {
            summary.api_stt_count += 1;
        }
        if rec.used_api_edit() {
            summary.api_edit_count += 1;
        }
        if rec.edit_status == "skipped_auto" {
            summary.auto_skipped_count += 1;
        }
        if let Some(sec) = rec.audio_seconds {
            summary.total_audio_seconds += sec;
            summary.audio_entries_count += 1;
        }
        if let Some(ms) = rec.delivery_ms {
            delivery_ms.push(ms);
        }

        summary.stt_cost_usd += rec.stt_cost_usd;
        summary.edit_cost_usd += rec.edit_cost_usd;
        summary.total_cost_usd += rec.total_cost_usd();
        if !rec.cost_complete() {
            summary.unknown_cost_count += 1;
        }
        summary.edit_prompt_tokens = summary
            .edit_prompt_tokens
            .saturating_add(rec.edit_prompt_tokens);
        summary.edit_completion_tokens = summary
            .edit_completion_tokens
            .saturating_add(rec.edit_completion_tokens);

        let route = rec.route();
        match route {
            RouteKind::LocalOnly => summary.local_only_count += 1,
            RouteKind::LocalSttApiEdit => summary.hybrid_count += 1,
            RouteKind::CloudStt => summary.cloud_stt_count += 1,
        }

        let bucket = day_map.entry(day_num).or_insert_with(|| DayBucket {
            day_num,
            year,
            month,
            day,
            label: format!("{day:02}.{month:02}"),
            ..Default::default()
        });
        bucket.total_count += 1;
        match route {
            RouteKind::LocalOnly => bucket.local_only_count += 1,
            RouteKind::LocalSttApiEdit => bucket.hybrid_count += 1,
            RouteKind::CloudStt => bucket.cloud_stt_count += 1,
        }
        bucket.stt_cost_usd += rec.stt_cost_usd;
        bucket.edit_cost_usd += rec.edit_cost_usd;
        if !rec.cost_complete() {
            bucket.unknown_cost_count += 1;
        }
        if let Some(sec) = rec.audio_seconds {
            bucket.audio_seconds += sec;
        }

        let stt_key = friendly_stt_label(rec);
        let stt_row = stt_map.entry(stt_key.clone()).or_insert_with(|| BreakdownRow {
            label: stt_key,
            ..Default::default()
        });
        stt_row.count += 1;
        stt_row.cost_usd += rec.stt_cost_usd;
        if !rec.stt_cost_complete {
            stt_row.unknown_cost_count += 1;
        }

        let edit_key = friendly_edit_label(rec);
        let edit_row = edit_map
            .entry(edit_key.clone())
            .or_insert_with(|| BreakdownRow {
                label: edit_key,
                ..Default::default()
            });
        edit_row.count += 1;
        edit_row.cost_usd += rec.edit_cost_usd;
        if !rec.edit_cost_complete {
            edit_row.unknown_cost_count += 1;
        }
        edit_row.prompt_tokens = edit_row.prompt_tokens.saturating_add(rec.edit_prompt_tokens);
        edit_row.completion_tokens = edit_row
            .completion_tokens
            .saturating_add(rec.edit_completion_tokens);
    }

    if !delivery_ms.is_empty() {
        delivery_ms.sort_unstable();
        summary.median_delivery_ms = Some(delivery_ms[delivery_ms.len() / 2]);
    }

    // Build continuous daily axis so zero-activity days are still visible on the chart.
    let range_start = match period {
        StatsPeriod::Days7 => today_num - 6,
        StatsPeriod::Days30 => today_num - 29,
        StatsPeriod::AllTime => day_map
            .keys()
            .next()
            .copied()
            .unwrap_or(today_num - 6)
            .min(today_num),
    };
    let range_end = day_map
        .keys()
        .next_back()
        .copied()
        .unwrap_or(today_num)
        .max(today_num);

    for d in range_start..=range_end {
        if let Some(existing) = day_map.remove(&d) {
            summary.days.push(existing);
        } else {
            let (year, month, day) = civil_from_days(d);
            summary.days.push(DayBucket {
                day_num: d,
                year,
                month,
                day,
                label: format!("{day:02}.{month:02}"),
                ..Default::default()
            });
        }
    }

    let mut stt_breakdown: Vec<BreakdownRow> = stt_map.into_values().collect();
    stt_breakdown.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    summary.stt_breakdown = stt_breakdown;

    let mut edit_breakdown: Vec<BreakdownRow> = edit_map.into_values().collect();
    edit_breakdown.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    summary.edit_breakdown = edit_breakdown;

    summary
}

pub fn format_usd(amount: f64) -> String {
    if !amount.is_finite() || amount <= 0.0 {
        return "$0.00".to_string();
    }
    if amount < 0.001 {
        format!("${amount:.5}")
    } else if amount < 0.1 {
        format!("${amount:.4}")
    } else if amount < 10.0 {
        format!("${amount:.3}")
    } else {
        format!("${amount:.2}")
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[derive(Clone, Debug)]
pub struct ServiceStatus {
    pub active: bool,
    pub pid: Option<u32>,
    pub rss_mib: Option<f64>,
    pub onnx_model_cached: bool,
    pub onnx_likely_loaded: bool,
}

fn pid_rss_mib(pid: u32) -> Option<f64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(kb) = rest.split_whitespace().next()
            && let Ok(val) = kb.parse::<f64>()
        {
            return Some(val / 1024.0);
        }
    }
    None
}

pub fn query_service_status() -> ServiceStatus {
    let onnx_model_cached = local_onnx::model_dir().is_some();
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "ActiveState",
            "-p",
            "MainPID",
            "--value",
            "velo-native.service",
        ])
        .output()
        .ok();
    let mut active = false;
    let mut pid = None;
    if let Some(out) = output
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        if let Some(state) = lines.next() {
            active = state.trim() == "active";
        }
        if let Some(pid_str) = lines.next()
            && let Ok(parsed) = pid_str.trim().parse::<u32>()
            && parsed > 0
        {
            pid = Some(parsed);
        }
    }
    let rss_mib = if active {
        pid.and_then(pid_rss_mib)
    } else {
        None
    };
    let onnx_likely_loaded = rss_mib.is_some_and(|r| r >= 180.0);
    ServiceStatus {
        active,
        pid,
        rss_mib,
        onnx_model_cached,
        onnx_likely_loaded,
    }
}

pub fn systemctl_action(action: &str) -> Result<()> {
    let status = Command::new("systemctl")
        .args(["--user", action, "velo-native.service"])
        .status()
        .with_context(|| format!("systemctl --user {action} velo-native.service"))?;
    if !status.success() {
        bail!("Команда systemctl {action} завершилась с ошибкой ({status})");
    }
    Ok(())
}

pub fn format_duration(seconds: f64) -> String {
    let total = seconds.round() as u64;
    if total < 60 {
        format!("{total} с")
    } else if total < 3600 {
        let m = total / 60;
        let s = total % 60;
        if s == 0 {
            format!("{m} мин")
        } else {
            format!("{m} мин {s} с")
        }
    } else {
        let h = total / 3600;
        let m = (total % 3600) / 60;
        format!("{h} ч {m} мин")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_timings_jsonl_computes_windows_and_median_and_ignores_corrupt_lines() {
        let path = std::env::temp_dir().join(format!(
            "velo-stats-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let now = 1_800_000_000u64;
        let content = format!(
            concat!(
                "{{\"ts\":{},\"provider\":\"local\",\"audio_seconds\":5.0,\"stop_to_delivery_seconds\":0.08,\"edit_status\":\"skipped_auto\"}}\n",
                "{{\"ts\":{},\"provider\":\"local\",\"audio_seconds\":10.0,\"stop_to_delivery_seconds\":0.16,\"edit_status\":\"skipped_auto\"}}\n",
                "{{\"ts\":{},\"provider\":\"openrouter\",\"audio_seconds\":20.0,\"stop_to_delivery_seconds\":1.20,\"edit_status\":\"ok\"}}\n",
                "{{not valid json\n"
            ),
            now - 100,
            now - 3 * 86_400,
            now - 10 * 86_400,
        );
        fs::write(&path, content).unwrap();
        let st = load_timings_from(&path, now);
        assert_eq!(st.total_count, 3);
        assert_eq!(st.today_count, 1);
        assert_eq!(st.week_count, 2);
        assert!((st.total_audio_seconds - 35.0).abs() < 1e-6);
        assert!((st.today_audio_seconds - 5.0).abs() < 1e-6);
        assert!((st.week_audio_seconds - 15.0).abs() < 1e-6);
        assert_eq!(st.local_count, 2);
        assert_eq!(st.auto_skipped_count, 2);
        assert_eq!(st.median_delivery_ms, Some(160));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn formats_human_durations_and_usd() {
        assert_eq!(format_duration(42.0), "42 с");
        assert_eq!(format_duration(120.0), "2 мин");
        assert_eq!(format_duration(135.0), "2 мин 15 с");
        assert_eq!(format_duration(3720.0), "1 ч 2 мин");
        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(0.00023), "$0.00023");
        assert_eq!(format_usd(0.01025), "$0.0103");
        assert_eq!(format_usd(1.25), "$1.250");
        assert_eq!(format_usd(12.345), "$12.35");
    }

    #[test]
    fn parses_iso8601_timestamps_with_offsets() {
        let utc = parse_iso8601_unix("2026-11-12T12:46:15.046717+00:00").unwrap();
        let z = parse_iso8601_unix("2026-11-12T12:46:15Z").unwrap();
        let plus7 = parse_iso8601_unix("2026-11-12T19:46:15+07:00").unwrap();
        assert_eq!(utc, z);
        assert_eq!(utc, plus7);
        assert!(parse_iso8601_unix("not-a-date").is_none());
    }

    #[test]
    fn summarizes_openrouter_local_and_plusvibe_attempts() {
        let attempts = vec![
            json!({
                "provider": "local",
                "model": "gigaam-v3-e2e-rnnt",
                "error_kind": "none",
                "usage": {"cost": 0.0}
            }),
            json!({
                "provider": "openrouter",
                "model": "google/gemini-3.1-flash-lite",
                "error_kind": "none",
                "usage": {"cost": 0.00023, "prompt_tokens": 200, "completion_tokens": 90}
            }),
        ];
        let s = summarize_attempts(&attempts);
        assert!(s.complete);
        assert_eq!(s.local_calls, 1);
        assert_eq!(s.openrouter_calls, 1);
        assert!((s.cost_usd - 0.00023).abs() < 1e-9);
        assert_eq!(s.prompt_tokens, 200);
        assert_eq!(s.completion_tokens, 90);

        let pv = vec![json!({
            "provider": "plusvibe",
            "model": "whisper-large-v3-turbo",
            "error_kind": "none",
            "usage": {"provider_reported_cost": 0.01}
        })];
        let s_pv = summarize_attempts(&pv);
        assert!(!s_pv.complete);
        assert_eq!(s_pv.plusvibe_calls, 1);
        assert_eq!(s_pv.cost_usd, 0.0);
    }

    #[test]
    fn unifies_legacy_costs_native_timings_and_session_backfill() {
        let dir = std::env::temp_dir().join(format!(
            "velo-analytics-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let now = 1_796_641_600u64; // 2026-12-07
        // Legacy costs.jsonl with duplicate session_id (last wins) + local + cloud + unknown
        let legacy_path = dir.join("costs.jsonl");
        fs::write(
            &legacy_path,
            concat!(
                "{\"time\":\"2026-12-03T10:00:00+00:00\",\"chunks\":2,\"speech_usd\":0.0010,\"edit_usd\":0.0002,\"known_usd\":0.0012,\"complete\":true,\"edit_status\":\"ok\",\"session_id\":\"dup1\"}\n",
                "{\"time\":\"2026-12-03T10:00:05+00:00\",\"chunks\":2,\"speech_usd\":0.0015,\"edit_usd\":0.0003,\"known_usd\":0.0018,\"complete\":true,\"edit_status\":\"ok\",\"session_id\":\"dup1\"}\n",
                "{\"time\":\"2026-12-04T10:00:00+00:00\",\"chunks\":1,\"speech_usd\":0.0,\"edit_usd\":0.0,\"known_usd\":0.0,\"complete\":true,\"edit_status\":\"skipped_auto\",\"session_id\":\"loc1\"}\n",
                "{\"time\":\"2026-12-04T12:00:00+00:00\",\"chunks\":1,\"speech_usd\":0.0,\"edit_usd\":0.0001,\"known_usd\":0.0001,\"complete\":true,\"edit_status\":\"ok\",\"session_id\":\"hyb1\"}\n"
            ),
        )
        .unwrap();

        // Pre-upgrade native timing row without edit_cost_usd, backed by on-disk session edit-report.json
        let session_start_ns = (now - 30) as u128 * 1_000_000_000;
        let sess_path = sessions_dir.join(session_start_ns.to_string());
        fs::create_dir_all(&sess_path).unwrap();
        fs::write(
            sess_path.join("edit-report.json"),
            r#"{"provider":"openrouter","model":"google/gemini-3.1-flash-lite","api_attempts":[{"provider":"openrouter","model":"google/gemini-3.1-flash-lite","error_kind":"none","usage":{"cost":0.00025,"prompt_tokens":120,"completion_tokens":55}}]}"#,
        )
        .unwrap();

        let timings_path = dir.join("timings.jsonl");
        fs::write(
            &timings_path,
            format!(
                concat!(
                    "{{\"ts\":{},\"provider\":\"local\",\"model\":\"gigaam-v3-e2e-rnnt\",\"audio_seconds\":12.0,\"edit_status\":\"ok\",\"stop_to_delivery_seconds\":1.4}}\n",
                    "{{\"ts\":{},\"session_id\":\"new1\",\"provider\":\"local\",\"model\":\"gigaam-v3-e2e-rnnt\",\"audio_seconds\":3.0,\"edit_status\":\"skipped_auto\",\"stt_cost_usd\":0.0,\"stt_cost_complete\":true,\"edit_cost_usd\":0.0,\"edit_cost_complete\":true,\"stop_to_delivery_seconds\":0.15}}\n"
                ),
                now - 10,
                now - 2,
            ),
        )
        .unwrap();

        let recs = load_all_records_from(
            Some(&timings_path),
            Some(&sessions_dir),
            Some(&legacy_path),
        );
        assert_eq!(recs.len(), 5);

        let sum = summarize_period(&recs, StatsPeriod::Days7, now);
        assert_eq!(sum.total_count, 5);
        assert_eq!(sum.legacy_count, 3);
        assert_eq!(sum.native_count, 2);
        assert_eq!(sum.local_only_count, 2); // loc1 + new1
        assert_eq!(sum.hybrid_count, 2); // hyb1 + backfilled native
        assert_eq!(sum.cloud_stt_count, 1); // dup1 (deduplicated)
        assert_eq!(sum.unknown_cost_count, 0);
        assert!((sum.stt_cost_usd - 0.0015).abs() < 1e-9);
        assert!((sum.edit_cost_usd - (0.0003 + 0.0001 + 0.00025)).abs() < 1e-9);
        assert_eq!(sum.edit_prompt_tokens, 120);
        assert_eq!(sum.edit_completion_tokens, 55);
        assert_eq!(sum.days.len(), 7);

        // Verify AllTime spans from earliest record through today with continuous days
        let all = summarize_period(&recs, StatsPeriod::AllTime, now);
        assert_eq!(all.total_count, 5);
        assert_eq!(all.days.len(), 5); // Dec 3, 4, 5, 6, 7
        assert_eq!(format_tokens(500), "500");
        assert_eq!(format_tokens(1_250), "1.2k");
        assert_eq!(format_tokens(2_500_000), "2.5M");

        let _ = fs::remove_dir_all(&dir);
    }
}
