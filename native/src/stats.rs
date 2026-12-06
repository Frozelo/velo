//! Live dashboard statistics (from `timings.jsonl`) and systemd service status.

use crate::{local_onnx, sessions};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs,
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

pub fn timings_path() -> Option<PathBuf> {
    sessions::root()
        .ok()
        .and_then(|r| r.parent().map(|p| p.join("timings.jsonl")))
}

pub fn load_timings() -> TimingStats {
    let Some(path) = timings_path() else {
        return TimingStats::default();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    load_timings_from(&path, now)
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
    fn formats_human_durations() {
        assert_eq!(format_duration(42.0), "42 с");
        assert_eq!(format_duration(120.0), "2 мин");
        assert_eq!(format_duration(135.0), "2 мин 15 с");
        assert_eq!(format_duration(3720.0), "1 ч 2 мин");
    }
}
