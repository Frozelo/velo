//! Streaming sequential chunk transcription pipeline (`pause-v1`).
//!
//! Reads raw S16LE 16 kHz mono PCM from a channel while recording, journals every byte
//! to `audio.pcm`, splits on pauses (4–7 s), transcribes chunks sequentially in a
//! single background worker (preventing overlapping API calls), handles silent tails,
//! trivial presses, key-release click tails, and `full.wav` fallback.

use crate::{audio, segmenter, sessions};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub struct ChunkResponse {
    pub text: String,
    pub usage: Value,
    pub provider: &'static str,
    pub model: String,
    pub attempts: Vec<Value>,
}

pub struct TranscribedStream {
    pub text: String,
    pub provider: &'static str,
    pub model: String,
    pub usage: Value,
    pub attempts: Vec<Value>,
    pub chunks: usize,
    pub boundaries: Vec<usize>,
    pub total_bytes: usize,
    pub stop_to_text: Duration,
}

pub enum StreamOutcome {
    Transcribed(TranscribedStream),
    Trivial,
    Cancelled {
        stage: &'static str,
        total_bytes: usize,
        chunks: usize,
        boundaries: Vec<usize>,
    },
}

struct ChunkJob {
    index: usize,
    pcm: Vec<u8>,
    skip_silence: bool,
}

enum ChunkResult {
    Ok {
        text: String,
        usage: Value,
        provider: &'static str,
        model: String,
        attempts: Vec<Value>,
    },
    EmptyAudible {
        usage: Value,
        attempts: Vec<Value>,
    },
    Cancelled,
    Err(anyhow::Error),
}

fn join_raw_parts(parts: &[String]) -> String {
    parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn process_chunk<F>(
    session: &Path,
    job: ChunkJob,
    cancel: &AtomicBool,
    transcribe: &mut F,
) -> ChunkResult
where
    F: FnMut(&[u8], bool, &AtomicBool) -> Result<ChunkResponse>,
{
    if cancel.load(Ordering::Relaxed) {
        return ChunkResult::Cancelled;
    }
    let chunk_path = session.join(format!("chunk-{:06}.json", job.index));
    if let Ok(saved) = sessions::read_json(&chunk_path)
        && let Some(text) = saved["text"].as_str()
    {
        return ChunkResult::Ok {
            text: text.to_string(),
            usage: saved.get("usage").cloned().unwrap_or_else(|| json!({})),
            provider: "cached",
            model: saved["model"].as_str().unwrap_or("").to_string(),
            attempts: Vec::new(),
        };
    }
    if job.skip_silence && segmenter::is_quiet(&job.pcm) {
        let usage = json!({"skipped_silence": true, "cost": 0.0});
        let _ = sessions::atomic_json(&chunk_path, &json!({"text": "", "usage": usage}), false);
        return ChunkResult::Ok {
            text: String::new(),
            usage,
            provider: "skipped",
            model: String::new(),
            attempts: Vec::new(),
        };
    }
    let wav = audio::wav(&job.pcm);
    match transcribe(&wav, true, cancel) {
        Ok(resp) => {
            let trimmed = resp.text.trim().to_string();
            if trimmed.is_empty() && !segmenter::is_quiet(&job.pcm) {
                let _ = sessions::atomic_json(
                    &session.join(format!("empty-{:06}.json", job.index)),
                    &json!({"usage": resp.usage}),
                    false,
                );
                return ChunkResult::EmptyAudible {
                    usage: resp.usage,
                    attempts: resp.attempts,
                };
            }
            let _ = sessions::atomic_json(
                &chunk_path,
                &json!({
                    "text": trimmed,
                    "usage": resp.usage,
                    "provider": resp.provider,
                    "model": resp.model,
                }),
                false,
            );
            ChunkResult::Ok {
                text: trimmed,
                usage: resp.usage,
                provider: resp.provider,
                model: resp.model,
                attempts: resp.attempts,
            }
        }
        Err(_) if cancel.load(Ordering::Relaxed) => ChunkResult::Cancelled,
        Err(err) => ChunkResult::Err(err),
    }
}

pub fn run_stream<F, OnStop>(
    session: &Path,
    pcm_rx: mpsc::Receiver<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    on_capture_done: OnStop,
    mut transcribe: F,
) -> Result<StreamOutcome>
where
    F: FnMut(&[u8], bool, &AtomicBool) -> Result<ChunkResponse> + Send + 'static,
    OnStop: FnOnce(),
{
    let mut journal = sessions::open_audio_journal(session)?;
    let mut seg = segmenter::Segmenter::new();
    let mut boundaries: Vec<usize> = Vec::new();
    sessions::atomic_json(&session.join("boundaries.json"), &json!(boundaries), false)?;

    let (chunk_tx, chunk_rx) = mpsc::channel::<ChunkJob>();
    let worker_session = session.to_path_buf();
    let worker_cancel = cancel.clone();
    let worker = thread::spawn(move || {
        let mut results = Vec::new();
        while let Ok(job) = chunk_rx.recv() {
            results.push(process_chunk(
                &worker_session,
                job,
                &worker_cancel,
                &mut transcribe,
            ));
        }
        (results, transcribe)
    });

    let mut audible_chunks = false;
    let mut chunk_meta: Vec<(usize, f64)> = Vec::new();
    let mut chunk_tx_opt = Some(chunk_tx);

    while let Ok(data) = pcm_rx.recv() {
        if data.is_empty() {
            continue;
        }
        journal.write_all(&data)?;
        for pcm in seg.feed(&data) {
            journal.sync_all()?;
            let end = boundaries.last().copied().unwrap_or(0) + pcm.len();
            boundaries.push(end);
            sessions::atomic_json(&session.join("boundaries.json"), &json!(boundaries), false)?;
            if !segmenter::is_quiet(&pcm) {
                audible_chunks = true;
            }
            let index = chunk_meta.len();
            chunk_meta.push((pcm.len(), segmenter::rms(&pcm)));
            if let Some(tx) = &chunk_tx_opt {
                let _ = tx.send(ChunkJob {
                    index,
                    pcm,
                    skip_silence: true,
                });
            }
        }
    }

    journal.sync_all()?;
    drop(journal);
    let stopped_at = Instant::now();
    on_capture_done();

    if cancel.load(Ordering::Relaxed) {
        chunk_tx_opt.take();
        let _ = worker.join();
        let tail = seg.finish();
        let total_bytes = boundaries.last().copied().unwrap_or(0) + tail.len();
        return Ok(StreamOutcome::Cancelled {
            stage: "cancelled_before_api",
            total_bytes,
            chunks: chunk_meta.len(),
            boundaries,
        });
    }

    let tail = seg.finish();
    let total_bytes = boundaries.last().copied().unwrap_or(0) + tail.len();
    if segmenter::is_trivial_press(total_bytes, audible_chunks, &tail, !chunk_meta.is_empty()) {
        chunk_tx_opt.take();
        let _ = worker.join();
        return Ok(StreamOutcome::Trivial);
    }

    if !tail.is_empty() {
        let end = boundaries.last().copied().unwrap_or(0) + tail.len();
        boundaries.push(end);
        sessions::atomic_json(&session.join("boundaries.json"), &json!(boundaries), false)?;
        let skip_tail = !chunk_meta.is_empty();
        let index = chunk_meta.len();
        chunk_meta.push((tail.len(), segmenter::rms(&tail)));
        if let Some(tx) = &chunk_tx_opt {
            let _ = tx.send(ChunkJob {
                index,
                pcm: tail,
                skip_silence: skip_tail,
            });
        }
    }

    if chunk_meta.is_empty() {
        chunk_tx_opt.take();
        let _ = worker.join();
        return Ok(StreamOutcome::Trivial);
    }

    chunk_tx_opt.take();
    let (outcomes, mut transcribe) = worker
        .join()
        .map_err(|_| anyhow::anyhow!("Chunk transcription worker panicked"))?;

    if cancel.load(Ordering::Relaxed) {
        return Ok(StreamOutcome::Cancelled {
            stage: "cancelled_during_api",
            total_bytes,
            chunks: chunk_meta.len(),
            boundaries,
        });
    }

    let mut all_attempts = Vec::new();
    let mut chunk_usages = Vec::new();
    let mut parts: Vec<Option<String>> = Vec::with_capacity(outcomes.len());
    let mut empty_indices = Vec::new();
    let mut first_error: Option<anyhow::Error> = None;
    let mut last_provider: &'static str = "unknown";
    let mut last_model = String::new();

    for (idx, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            ChunkResult::Ok {
                text,
                usage,
                provider,
                model,
                attempts,
            } => {
                all_attempts.extend(attempts);
                chunk_usages.push(usage);
                if provider != "skipped" && provider != "cached" {
                    last_provider = provider;
                    last_model = model;
                }
                parts.push(Some(text));
            }
            ChunkResult::EmptyAudible { usage, attempts } => {
                all_attempts.extend(attempts);
                chunk_usages.push(usage);
                empty_indices.push(idx);
                parts.push(None);
            }
            ChunkResult::Cancelled => {
                return Ok(StreamOutcome::Cancelled {
                    stage: "cancelled_during_api",
                    total_bytes,
                    chunks: chunk_meta.len(),
                    boundaries,
                });
            }
            ChunkResult::Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
                parts.push(None);
            }
        }
    }

    if let Some(err) = first_error {
        return Err(err).with_context(|| format!("Recording retained at {}", session.display()));
    }

    let mut final_text = String::new();
    if !empty_indices.is_empty() {
        let is_click_tail = chunk_meta.len() > 1
            && empty_indices == [chunk_meta.len() - 1]
            && chunk_meta
                .last()
                .is_some_and(|&(len, r)| len < segmenter::RATE * 2 && r < segmenter::TAIL_CLICK_RMS_THRESHOLD);
        if is_click_tail {
            let prefix: Vec<String> = parts[..parts.len() - 1]
                .iter()
                .filter_map(|p| p.clone())
                .collect();
            final_text = join_raw_parts(&prefix);
        }
        if final_text.is_empty() {
            // Fallback to full.wav when an audible fragment yields empty text.
            let mut full_pcm = fs::read(session.join("audio.pcm"))
                .context("Could not read audio.pcm for full.wav fallback")?;
            full_pcm.truncate(full_pcm.len() / 2 * 2);
            let full_wav = audio::wav(&full_pcm);
            let full_wav_path = session.join("full.wav");
            let _ = fs::remove_file(&full_wav_path);
            sessions::private_write(&full_wav_path, &full_wav)?;
            let full_resp = transcribe(&full_wav, false, &cancel)?;
            all_attempts.extend(full_resp.attempts);
            sessions::atomic_json(&session.join("full-usage.json"), &full_resp.usage, false)?;
            chunk_usages.push(full_resp.usage);
            last_provider = full_resp.provider;
            last_model = full_resp.model;
            final_text = full_resp.text.trim().to_string();
            if final_text.is_empty() {
                bail!("Не удалось распознать и полную запись; аудио сохранено");
            }
        }
    } else {
        let valid: Vec<String> = parts.into_iter().flatten().collect();
        final_text = join_raw_parts(&valid);
    }

    if final_text.is_empty() {
        if !audible_chunks && total_bytes < segmenter::RATE * 2 {
            return Ok(StreamOutcome::Trivial);
        }
        bail!("Сервис вернул пустой текст.");
    }

    Ok(StreamOutcome::Transcribed(TranscribedStream {
        text: final_text,
        provider: last_provider,
        model: last_model,
        usage: json!({"chunks": chunk_usages}),
        attempts: all_attempts,
        chunks: chunk_meta.len(),
        boundaries,
        total_bytes,
        stop_to_text: stopped_at.elapsed(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::{Mutex, atomic::AtomicUsize},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "velo-pipeline-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tone_pcm(amplitude: i16, seconds: f64) -> Vec<u8> {
        let samples = (segmenter::RATE as f64 * seconds) as usize;
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let v = if i % 2 == 0 { amplitude } else { -amplitude };
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn feed_pcm(pcm: Vec<u8>) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for part in pcm.chunks(8192) {
                let _ = tx.send(part.to_vec());
            }
        });
        rx
    }

    #[test]
    fn silent_tail_is_skipped_without_api_call_and_writes_boundaries_and_chunks() {
        let f = Fixture::new();
        let mut pcm = tone_pcm(3000, 4.5);
        pcm.extend_from_slice(&vec![0u8; (0.45 * segmenter::RATE as f64) as usize * 2]);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let capture_done = Arc::new(AtomicBool::new(false));
        let capture_done_ref = capture_done.clone();

        let outcome = run_stream(
            &f.0,
            feed_pcm(pcm),
            Arc::new(AtomicBool::new(false)),
            move || capture_done_ref.store(true, Ordering::Relaxed),
            move |_wav, _allow_empty, _cancel| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                Ok(ChunkResponse {
                    text: "Привет мир".into(),
                    usage: json!({"cost": 0.001}),
                    provider: "local",
                    model: "gigaam".into(),
                    attempts: vec![json!({"http_status": 200})],
                })
            },
        )
        .unwrap();

        assert!(capture_done.load(Ordering::Relaxed));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        match outcome {
            StreamOutcome::Transcribed(t) => {
                assert_eq!(t.text, "Привет мир");
                assert_eq!(t.chunks, 2);
                assert_eq!(t.boundaries.len(), 2);
            }
            _ => panic!("expected Transcribed"),
        }
        let boundaries = sessions::read_json(&f.0.join("boundaries.json")).unwrap();
        assert_eq!(boundaries.as_array().unwrap().len(), 2);
        assert_eq!(
            sessions::read_json(&f.0.join("chunk-000000.json")).unwrap()["text"],
            "Привет мир"
        );
        let skipped = sessions::read_json(&f.0.join("chunk-000001.json")).unwrap();
        assert_eq!(skipped["text"], "");
        assert_eq!(skipped["usage"]["skipped_silence"], true);
    }

    #[test]
    fn trivial_short_silent_press_makes_no_api_call() {
        let f = Fixture::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let outcome = run_stream(
            &f.0,
            feed_pcm(vec![0u8; 2676]),
            Arc::new(AtomicBool::new(false)),
            || {},
            move |_, _, _| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                panic!("API must not be called for trivial press");
            },
        )
        .unwrap();
        assert!(matches!(outcome, StreamOutcome::Trivial));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn click_tail_empty_transcript_reuses_recognized_prefix_without_full_fallback() {
        let f = Fixture::new();
        let mut pcm = tone_pcm(3000, 4.5);
        pcm.extend_from_slice(&vec![0u8; (0.3 * segmenter::RATE as f64) as usize * 2]);
        // 0.4s tail with a small key-release click (frame RMS >= 30, whole-tail RMS < 45)
        let mut tail = vec![0u8; (0.4 * segmenter::RATE as f64) as usize * 2];
        for chunk in tail[..640].chunks_exact_mut(2) {
            chunk.copy_from_slice(&50i16.to_le_bytes());
        }
        pcm.extend_from_slice(&tail);

        let replies = Arc::new(Mutex::new(vec!["Первая фраза".to_string(), String::new()]));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let outcome = run_stream(
            &f.0,
            feed_pcm(pcm),
            Arc::new(AtomicBool::new(false)),
            || {},
            move |_, _, _| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                let text = replies.lock().unwrap().remove(0);
                Ok(ChunkResponse {
                    text,
                    usage: json!({"cost": 0.001}),
                    provider: "local",
                    model: "gigaam".into(),
                    attempts: vec![],
                })
            },
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        match outcome {
            StreamOutcome::Transcribed(t) => assert_eq!(t.text, "Первая фраза"),
            _ => panic!("expected Transcribed"),
        }
        assert!(!f.0.join("full.wav").exists());
    }

    #[test]
    fn audible_empty_chunk_falls_back_to_full_wav() {
        let f = Fixture::new();
        let pcm = tone_pcm(3000, 0.5);
        let replies = Arc::new(Mutex::new(vec![String::new(), "Полный текст".to_string()]));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let outcome = run_stream(
            &f.0,
            feed_pcm(pcm),
            Arc::new(AtomicBool::new(false)),
            || {},
            move |_, _, _| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                let text = replies.lock().unwrap().remove(0);
                Ok(ChunkResponse {
                    text,
                    usage: json!({"cost": 0.002}),
                    provider: "openrouter",
                    model: "whisper".into(),
                    attempts: vec![],
                })
            },
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        match outcome {
            StreamOutcome::Transcribed(t) => assert_eq!(t.text, "Полный текст"),
            _ => panic!("expected Transcribed"),
        }
        assert!(f.0.join("full.wav").exists());
        assert!(f.0.join("full-usage.json").exists());
    }

    #[test]
    fn cancel_preserves_audio_without_api_request() {
        let f = Fixture::new();
        let pcm = tone_pcm(3000, 0.5);
        let cancel = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let outcome = run_stream(
            &f.0,
            feed_pcm(pcm),
            cancel,
            || {},
            move |_, _, _| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                panic!("API must not be called when cancelled");
            },
        )
        .unwrap();
        assert!(matches!(outcome, StreamOutcome::Cancelled { .. }));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(f.0.join("audio.pcm").exists());
    }

    #[test]
    fn sequential_order_and_streaming_during_recording() {
        let f = Fixture::new();
        let (tx, rx) = mpsc::channel();
        let seen_before_stop = Arc::new(AtomicUsize::new(0));
        let seen_ref = seen_before_stop.clone();
        let capture_finished = Arc::new(AtomicBool::new(false));
        let capture_finished_ref = capture_finished.clone();

        let feeder = thread::spawn(move || {
            // Send 4.5s tone + 0.3s silence -> triggers chunk 0 immediately while still recording.
            let mut first = tone_pcm(3000, 4.5);
            first.extend_from_slice(&vec![0u8; (0.3 * segmenter::RATE as f64) as usize * 2]);
            for part in first.chunks(8192) {
                tx.send(part.to_vec()).unwrap();
            }
            // Wait briefly so chunk 0 worker processes it BEFORE capture ends.
            let deadline = Instant::now() + Duration::from_secs(2);
            while seen_ref.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            // Send second spoken phrase as tail.
            let second = tone_pcm(3000, 0.6);
            tx.send(second).unwrap();
        });

        let counter = Arc::new(AtomicUsize::new(0));
        let seen_for_cb = seen_before_stop.clone();
        let outcome = run_stream(
            &f.0,
            rx,
            Arc::new(AtomicBool::new(false)),
            move || capture_finished_ref.store(true, Ordering::Relaxed),
            move |_, _, _| {
                let n = counter.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    seen_for_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(ChunkResponse {
                    text: if n == 0 { "Часть один." } else { "Часть два." }.into(),
                    usage: json!({"cost": 0.0}),
                    provider: "local",
                    model: "gigaam".into(),
                    attempts: vec![],
                })
            },
        )
        .unwrap();
        feeder.join().unwrap();
        assert_eq!(
            seen_before_stop.load(Ordering::Relaxed),
            1,
            "Chunk 0 must be sent while recording is still open"
        );
        assert!(capture_finished.load(Ordering::Relaxed));
        match outcome {
            StreamOutcome::Transcribed(t) => assert_eq!(t.text, "Часть один. Часть два."),
            _ => panic!("expected Transcribed"),
        }
    }
}
