mod api;
mod app_ui;
mod audio;
mod history;
mod linux;
mod local_onnx;
mod pipeline;
mod polish;
mod recovery;
mod segmenter;
mod sessions;
mod settings;
mod settings_ui;
mod stats;
mod text_post;
mod ui;

use anyhow::{Context, Result, bail};
use sessions::private_write;
use std::{
    env,
    fs::OpenOptions,
    os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Idle,
    Recording,
    Locked,
    Processing,
    Ready,
    Error,
}

pub struct SessionControl {
    pub id: u64,
    pub stop: Arc<AtomicBool>,
    pub cancel: Arc<AtomicBool>,
    pub level: Arc<AtomicU32>,
}

pub enum Event {
    StartRecording(SessionControl),
    RecordingStopped { id: u64 },
    Phase { id: u64, phase: Phase },
    Error { id: Option<u64>, message: String },
}

struct RecordingSlotGuard {
    slot: Arc<AtomicBool>,
    released: bool,
}

impl RecordingSlotGuard {
    fn new(slot: Arc<AtomicBool>) -> Self {
        Self {
            slot,
            released: false,
        }
    }

    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.slot.store(false, Ordering::Release);
        }
    }
}

impl Drop for RecordingSlotGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn run_session_job(
    id: u64,
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    recording_slot: Arc<AtomicBool>,
    api_state: Arc<Mutex<Option<api::Api>>>,
    delivery_lock: Arc<Mutex<()>>,
    events: mpsc::Sender<Event>,
) {
    let mut slot_guard = RecordingSlotGuard::new(recording_slot);
    let mut saved_session: Option<sessions::Session> = None;
    let mut report = serde_json::json!({
        "outcome": "failed",
        "stage": "capture",
        "segmentation": "pause-v1",
    });

    let outcome: Result<Option<Phase>> = (|| {
        // Freeze the route for this recording; settings changes apply
        // to the next job without rebuilding the pooled HTTP client.
        let config = settings::effective_config()?;
        let provider = config.provider;
        report["provider_mode"] = serde_json::json!(provider.as_str());
        let target = linux::focused_window();
        report["target_window_id"] = target
            .as_ref()
            .and_then(|w| w.get("id"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let recording = sessions::create()?;
        let session = recording.path.clone();
        saved_session = Some(recording);

        let started = Instant::now();
        let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<u8>>();
        let capture_stop = stop.clone();
        let capture_level = level.clone();
        let capture_handle = thread::spawn(move || {
            audio::capture_stream_with_level(
                capture_stop,
                Duration::from_secs(600),
                pcm_tx,
                Some(capture_level),
            )
        });

        let api_for_chunks = api_state.clone();
        let events_for_stop = events.clone();
        let level_for_stop = level.clone();
        let mut captured_at: Option<Instant> = None;
        let stream_result = pipeline::run_stream(
            &session,
            pcm_rx,
            cancel.clone(),
            || {
                level_for_stop.store(0.0f32.to_bits(), Ordering::Relaxed);
                slot_guard.release();
                captured_at = Some(Instant::now());
                let _ = events_for_stop.send(Event::RecordingStopped { id });
            },
            move |wav, allow_empty, cancel_flag| {
                let mut guard = api_for_chunks
                    .lock()
                    .map_err(|_| anyhow::anyhow!("API lock poisoned"))?;
                if guard.is_none() {
                    *guard = Some(api::Api::with_provider(provider)?);
                }
                let api = guard.as_mut().unwrap();
                api.set_provider(provider);
                let resp = if allow_empty {
                    api.transcribe_chunk(wav, cancel_flag)?
                } else {
                    api.transcribe(wav, cancel_flag)?
                };
                Ok(pipeline::ChunkResponse {
                    text: resp.text,
                    usage: resp.usage,
                    provider: resp.provider,
                    model: resp.model,
                    attempts: api.attempts.clone(),
                })
            },
        );
        slot_guard.release();
        let capture_res = capture_handle
            .join()
            .map_err(|_| anyhow::anyhow!("PipeWire capture thread panicked"))?;
        report["capture_seconds"] = serde_json::json!(started.elapsed().as_secs_f64());

        if let Err(err) = capture_res {
            report["capture_error"] = serde_json::json!(err.to_string());
            return Err(err);
        }

        let transcribed = match stream_result? {
            pipeline::StreamOutcome::Trivial => {
                saved_session.take();
                sessions::discard(&session);
                return Ok(Some(Phase::Idle));
            }
            pipeline::StreamOutcome::Cancelled {
                stage,
                total_bytes,
                chunks,
                boundaries,
            } => {
                if total_bytes == 0 {
                    saved_session.take();
                    sessions::discard(&session);
                } else {
                    report["outcome"] = serde_json::json!(stage);
                    report["audio_seconds"] = serde_json::json!(total_bytes as f64 / 32000.0);
                    report["chunks"] = serde_json::json!(chunks);
                    report["boundaries"] = serde_json::json!(boundaries);
                }
                return Ok(Some(Phase::Idle));
            }
            pipeline::StreamOutcome::Transcribed(t) => t,
        };

        report["audio_seconds"] = serde_json::json!(transcribed.total_bytes as f64 / 32000.0);
        report["chunks"] = serde_json::json!(transcribed.chunks);
        report["chunk_seconds"] = serde_json::json!(
            transcribed
                .boundaries
                .iter()
                .enumerate()
                .map(|(i, &end)| {
                    let prev = if i == 0 { 0 } else { transcribed.boundaries[i - 1] };
                    (end - prev) as f64 / 32000.0
                })
                .collect::<Vec<_>>()
        );
        report["api_attempts"] = serde_json::json!(transcribed.attempts);
        report["stop_to_text_seconds"] =
            serde_json::json!(transcribed.stop_to_text.as_secs_f64());
        report["provider"] = serde_json::json!(transcribed.provider);
        report["model"] = serde_json::json!(transcribed.model);
        report["stage"] = serde_json::json!("delivery");

        let glossary = text_post::load_glossary(None);
        let cleaned_text = text_post::clean(&transcribed.text, &glossary);
        if cleaned_text.is_empty() {
            if transcribed.total_bytes < segmenter::RATE * 2 {
                saved_session.take();
                sessions::discard(&session);
                return Ok(Some(Phase::Idle));
            }
            bail!("Сервис вернул пустой текст.");
        }

        let result_json = serde_json::json!({
            "text": cleaned_text,
            "provider": transcribed.provider,
            "model": transcribed.model,
            "usage": transcribed.usage,
        });
        sessions::atomic_json(&session.join("result.json"), &result_json, true)?;
        sessions::remove_audio_files(&session);

        let (run_polish, mut edit_status, edit_reason) = match config.polish {
            settings::PolishMode::Off => (false, "disabled", None),
            settings::PolishMode::Always => (true, "pending", Some("always")),
            settings::PolishMode::Auto => {
                let (needed, reason) = text_post::needs_polish(&cleaned_text, &glossary, 20);
                if needed {
                    (true, "pending", Some(reason))
                } else {
                    (false, "skipped_auto", Some(reason))
                }
            }
        };
        report["edit_reason"] = serde_json::json!(edit_reason);
        if run_polish && !cancel.load(Ordering::Relaxed) {
            report["stage"] = serde_json::json!("edit");
            let mut guard = api_state
                .lock()
                .map_err(|_| anyhow::anyhow!("API lock poisoned"))?;
            if guard.is_none() {
                *guard = Some(api::Api::with_provider(provider)?);
            }
            let api = guard.as_mut().unwrap();
            api.set_provider(provider);
            match polish::apply_with_glossary(&session, api, &glossary, &cancel) {
                Ok(()) => edit_status = "ok",
                Err(error) => {
                    eprintln!("Velo editor: {error}");
                    edit_status = "failed";
                }
            }
        }
        report["edit_status"] = serde_json::json!(edit_status);

        let text = sessions::saved_text(&session)?;
        report["stage"] = serde_json::json!("delivery");
        if !cancel.load(Ordering::Relaxed) {
            let _delivery_guard = delivery_lock
                .lock()
                .map_err(|_| anyhow::anyhow!("Delivery lock poisoned"))?;
            let delivery = linux::paste(&text, &target, &cancel)?;
            report["delivery_reason"] = serde_json::json!(delivery.reason);
            report["delivery_checked_window_ids"] = serde_json::json!(delivery.checked_windows);
            let pasted = delivery.pasted;
            report["outcome"] = serde_json::json!(if delivery.reason == "cancelled" {
                "cancelled_during_delivery"
            } else if pasted {
                "paste_requested"
            } else {
                "clipboard_only"
            });
            let delivery_secs = captured_at
                .map(|stopped| stopped.elapsed().as_secs_f64())
                .unwrap_or(transcribed.stop_to_text.as_secs_f64());
            let edit_label = match edit_reason {
                Some(reason) => format!("{edit_status}({reason})"),
                None => edit_status.to_string(),
            };
            println!(
                "Velo native: {} via {} (model={}, chunks={}, audio={:.2}s, stop->text={:.2}s, edit={}, stop->delivery={:.2}s)",
                if pasted {
                    "paste_requested"
                } else {
                    delivery.reason
                },
                transcribed.provider,
                transcribed.model,
                transcribed.chunks,
                transcribed.total_bytes as f64 / 32000.0,
                transcribed.stop_to_text.as_secs_f64(),
                edit_label,
                delivery_secs,
            );
            let session_id = session
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
            let stt_summary = stats::summarize_attempts(&transcribed.attempts);
            let effective_provider = if transcribed.provider == "local"
                && stt_summary.openrouter_calls > 0
            {
                "openrouter"
            } else if transcribed.provider == "local" && stt_summary.plusvibe_calls > 0 {
                "plusvibe"
            } else {
                transcribed.provider
            };
            let edit_summary = if matches!(edit_status, "disabled" | "skipped_auto") {
                None
            } else {
                stats::summarize_edit_report(&session)
            };
            let edit_cost_usd = edit_summary.as_ref().map_or(0.0, |e| e.cost_usd);
            let edit_cost_complete = match edit_status {
                "disabled" | "skipped_auto" => true,
                _ => edit_summary.as_ref().is_some_and(|e| e.complete),
            };
            let total_cost_usd = stt_summary.cost_usd + edit_cost_usd;
            let cost_complete = stt_summary.complete && edit_cost_complete;
            sessions::append_timing(&serde_json::json!({
                "ts": stats::now_unix_secs(),
                "session_id": session_id,
                "provider": effective_provider,
                "model": transcribed.model,
                "chunks": transcribed.chunks,
                "segmentation": "pause-v1",
                "audio_seconds": (transcribed.total_bytes as f64 / 32000.0 * 1000.0).round() / 1000.0,
                "stop_to_text_seconds": (transcribed.stop_to_text.as_secs_f64() * 1000.0).round() / 1000.0,
                "edit_status": edit_status,
                "edit_reason": edit_reason,
                "edit_provider": edit_summary.as_ref().and_then(|e| e.provider.as_deref()),
                "edit_model": edit_summary.as_ref().and_then(|e| e.model.as_deref()),
                "stt_cost_usd": stt_summary.cost_usd,
                "stt_cost_complete": stt_summary.complete,
                "stt_openrouter_calls": stt_summary.openrouter_calls,
                "stt_plusvibe_calls": stt_summary.plusvibe_calls,
                "stt_local_calls": stt_summary.local_calls,
                "edit_cost_usd": edit_cost_usd,
                "edit_cost_complete": edit_cost_complete,
                "edit_prompt_tokens": edit_summary.as_ref().map_or(0, |e| e.prompt_tokens),
                "edit_completion_tokens": edit_summary.as_ref().map_or(0, |e| e.completion_tokens),
                "total_cost_usd": total_cost_usd,
                "cost_complete": cost_complete,
                "stop_to_delivery_seconds": (delivery_secs * 1000.0).round() / 1000.0,
                "outcome": report["outcome"],
            }));
        } else {
            report["outcome"] = serde_json::json!("cancelled_after_api");
        }
        if let Some(stopped) = captured_at {
            report["capture_end_to_result_seconds"] =
                serde_json::json!(stopped.elapsed().as_secs_f64());
        }
        let cleaned = sessions::maybe_cleanup(Duration::from_secs(24 * 3600));
        if cleaned > 0 {
            eprintln!("Velo native: cleaned up {cleaned} expired sessions");
        }
        Ok(Some(Phase::Ready))
    })();

    if let Some(session) = saved_session
        && let Err(error) = private_write(
            &session.path.join("report.json"),
            &serde_json::to_vec(&report).unwrap(),
        )
    {
        eprintln!("Native diagnostics could not be saved: {error}");
    }
    let _ = match outcome {
        Ok(Some(phase)) => events.send(Event::Phase { id, phase }),
        Ok(None) => Ok(()),
        Err(error) => events.send(Event::Error {
            id: Some(id),
            message: format!("{error:#}"),
        }),
    };
}

fn held() -> Result<()> {
    if Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "velo-hold.service"])
        .status()
        .is_ok_and(|s| s.success())
    {
        bail!(
            "Python listener is active. For the native test stop it with: systemctl --user stop velo-hold.service. Restore with: systemctl --user start velo-hold.service"
        );
    }
    linux::check_input()?;
    if let Err(err) = linux::warm_uinput() {
        eprintln!("Velo native: uinput warmup deferred: {err}");
    }
    let cleaned = sessions::maybe_cleanup(Duration::from_secs(24 * 3600));
    if cleaned > 0 {
        eprintln!("Velo native: cleaned up {cleaned} expired sessions");
    }
    let runtime =
        PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is required")?);
    let instance = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(runtime.join("velo-native.lock"))?;
    // Keep the descriptor alive until the application exits. No stale PID file.
    if unsafe { libc::flock(instance.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("Another native Velo instance is running");
    }

    let (events, receiver) = mpsc::channel();
    let api_state: Arc<Mutex<Option<api::Api>>> = Arc::new(Mutex::new(None));
    let delivery_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));
    let recording_slot = Arc::new(AtomicBool::new(false));
    let next_id = Arc::new(AtomicU64::new(1));

    let keyboard_events = events.clone();
    thread::spawn(move || {
        let mut active_stop: Option<Arc<AtomicBool>> = None;
        let active_cancel: std::rc::Rc<std::cell::RefCell<Option<Arc<AtomicBool>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let cancel_for_check = active_cancel.clone();
        let mut active_id: u64 = 0;
        let slot_for_check = recording_slot.clone();
        let result = linux::listen_controller(
            move || {
                slot_for_check.load(Ordering::Acquire)
                    && !cancel_for_check
                        .borrow()
                        .as_ref()
                        .is_some_and(|c| c.load(Ordering::Relaxed))
            },
            move |action| match action {
                linux::HoldAction::Start => {
                    if recording_slot
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let id = next_id.fetch_add(1, Ordering::Relaxed);
                        let stop = Arc::new(AtomicBool::new(false));
                        let cancel = Arc::new(AtomicBool::new(false));
                        let level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
                        active_id = id;
                        active_stop = Some(stop.clone());
                        *active_cancel.borrow_mut() = Some(cancel.clone());
                        let _ = keyboard_events.send(Event::StartRecording(SessionControl {
                            id,
                            stop: stop.clone(),
                            cancel: cancel.clone(),
                            level: level.clone(),
                        }));
                        let slot = recording_slot.clone();
                        let api = api_state.clone();
                        let delivery = delivery_lock.clone();
                        let job_events = keyboard_events.clone();
                        thread::spawn(move || {
                            run_session_job(
                                id, stop, cancel, level, slot, api, delivery, job_events,
                            );
                        });
                    }
                }
                linux::HoldAction::Locked => {
                    eprintln!(
                        "Velo native: hands-free mode active (press Right Cmd again to stop)"
                    );
                    let _ = keyboard_events.send(Event::Phase {
                        id: active_id,
                        phase: Phase::Locked,
                    });
                }
                linux::HoldAction::Stop => {
                    if let Some(stop) = active_stop.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    *active_cancel.borrow_mut() = None;
                }
            },
        );
        if let Err(error) = result {
            let _ = events.send(Event::Error {
                id: None,
                message: format!("Keyboard: {error:#}"),
            });
        }
    });

    ui::run(receiver, false);
    Ok(())
}

fn main() -> Result<()> {
    // This executes before GTK initialization or any application thread exists.
    // A tiny Cairo capsule avoids allocating a GPU renderer by default.
    if env::var_os("GSK_RENDERER").is_none() {
        unsafe { env::set_var("GSK_RENDERER", "cairo") };
    }
    let args: Vec<_> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--version") => println!("velo-native {}", env!("CARGO_PKG_VERSION")),
        Some("--doctor") => {
            linux::check_input()?;
            linux::doctor_environment();
            match local_onnx::model_dir() {
                Some(dir) => println!(
                    "Local STT: embedded ONNX ready (model={}, dir={})",
                    local_onnx::MODEL_NAME,
                    dir.display()
                ),
                None => match api::local_stt_status() {
                    Some((url, model)) => println!("Local STT: HTTP daemon ({url}, model={model})"),
                    None => println!("Local STT: not detected (will use cloud fallback)"),
                },
            }
            if let Some((url, _)) = api::local_stt_status()
                && local_onnx::model_dir().is_some()
            {
                println!(
                    "Legacy daemon: velo-local-stt HTTP ({url}) is running (optional — embedded ONNX is used directly)"
                );
            }
            match settings::effective_config() {
                Ok(cfg) => println!(
                    "Config: provider={}, polish={} ({})",
                    cfg.provider.as_str(),
                    cfg.polish.as_str(),
                    settings::path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "unknown".into())
                ),
                Err(err) => println!("Config: invalid ({err})"),
            }
            let glossary = text_post::load_glossary(None);
            let glossary_path = text_post::default_glossary_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "unknown".into());
            println!(
                "Glossary: {} replacements, {} terms ({glossary_path})",
                glossary.replacements.len(),
                glossary.terms.len()
            );
            if let Ok(root) = sessions::root() {
                println!("Sessions: {}", root.display());
            }
            let hold_active = Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", "velo-hold.service"])
                .status()
                .is_ok_and(|s| s.success());
            println!(
                "Services: velo-hold.service={}",
                if hold_active { "active" } else { "inactive" }
            );
            println!(
                "GTK4: compiled (+ gtk4-layer-shell); PipeWire: native streaming backend; API keys are not read by doctor"
            );
        }
        Some("--capture-test") => {
            let seconds: u64 = args.get(2).map(String::as_str).unwrap_or("2").parse()?;
            if !(1..=10).contains(&seconds) {
                bail!("Capture test must last 1–10 seconds")
            }
            let pcm = audio::capture(
                Arc::new(AtomicBool::new(false)),
                Duration::from_secs(seconds),
            )?;
            let n = pcm.len() / 2;
            let rms = segmenter::rms(&pcm);
            println!(
                "Captured {:.2} seconds, mono S16LE, 16000 Hz; RMS {rms:.1}; audio discarded; no API requests",
                n as f64 / 16000.0
            );
        }
        Some("--transcribe-local") => {
            let wav_path = args
                .get(2)
                .context("Usage: velo-native --transcribe-local <path.wav>")?;
            let engine = local_onnx::global_engine().context(
                "Cached GigaAM v3 ONNX model not found (run scripts/setup-local-stt.sh or set VELO_LOCAL_MODEL_DIR)",
            )?;
            let wav = std::fs::read(wav_path)
                .with_context(|| format!("Could not read WAV file {wav_path}"))?;
            let res = engine.transcribe_wav(&wav)?;
            println!(
                "model={} audio={:.2}s infer={:.3}s segments={} rss={:.0}MiB",
                res.model,
                res.audio_seconds,
                res.infer_seconds,
                res.segments,
                local_onnx::rss_mib()
            );
            println!("{}", res.text);
        }
        Some("--demo") => {
            let (_send, receiver) = mpsc::channel();
            ui::run(receiver, true);
        }
        Some("--hold") => held()?,
        None | Some("--app") => app_ui::run(None)?,
        Some("--stats") => app_ui::run(Some("stats"))?,
        Some("--stats-summary") => {
            let records = stats::load_all_records();
            let summary = stats::summarize_period(
                &records,
                stats::StatsPeriod::AllTime,
                stats::now_unix_secs(),
            );
            println!(
                "Total: {} (native={}, legacy={})\nRoutes: local_only={} ({:.1}%), local_stt+api_edit={}, cloud_stt={}\nOpenRouter spend: {} (STT: {}, LLM edit: {}; unknown_cost_records={})\nDays in series: {}",
                summary.total_count,
                summary.native_count,
                summary.legacy_count,
                summary.local_only_count,
                summary.local_only_percent(),
                summary.hybrid_count,
                summary.cloud_stt_count,
                stats::format_usd(summary.total_cost_usd),
                stats::format_usd(summary.stt_cost_usd),
                stats::format_usd(summary.edit_cost_usd),
                summary.unknown_cost_count,
                summary.days.len(),
            );
        }
        Some("--history") => app_ui::run(Some("history"))?,
        Some("--dictionary") => app_ui::run(Some("dictionary"))?,
        Some("--settings") => app_ui::run(Some("settings"))?,
        Some("--history-list") => {
            for entry in sessions::list(&sessions::root()?, sessions::HISTORY_LIMIT)? {
                println!(
                    "{}\t{}\ttext={}\taudio={}",
                    entry.id,
                    entry.outcome(),
                    entry.has_result,
                    entry.has_audio
                );
            }
        }
        Some("--help" | "-h") | Some(_) => println!(
            "Velo native\n  (no args) / --app         open Velo desktop application (Overview, Stats, History, Dictionary, Settings)\n  --hold                    run background push-to-talk / double-tap daemon with Wayland capsule\n  --stats                   open desktop app on Statistics tab\n  --history                 open desktop app on History tab\n  --dictionary              open desktop app on Dictionary (glossary) tab\n  --settings                open desktop app on Settings tab\n  --doctor                  input, Wayland, embedded ONNX, config & glossary checks\n  --capture-test 2          native microphone test, no API\n  --transcribe-local a.wav  offline GigaAM v3 ONNX test on a 16 kHz mono WAV\n  --demo                    floating capsule preview (draggable across screen edges)\n  --history-list            list session metadata in the terminal, no text or API"
        ),
    }
    Ok(())
}
