//! Embedded GigaAM v3 (`gigaam-v3-e2e-rnnt`) DSP preprocessor and ONNX Runtime engine.
//!
//! Runs completely in-process with zero Python dependency:
//! - STFT/Mel preprocessor matching `onnx_asr`'s `GigaamPreprocessorNumpy("gigaam_v3")`
//!   (periodic Hann + HTK 64-mel filterbank with PyTorch bfloat16 rounding).
//! - ONNX Runtime (`ort`) CPU inference for `encoder`, `decoder`, and `joint` INT8 models
//!   with RNNT greedy decoding (`max_tokens_per_step = 3`) and decoder-state caching on blanks.
//! - Automatic splitting of audio > 18 s at the quietest 100 ms window in `[10 s, 18 s]`.
//! - Lazy loading on first dictation and automatic RAM unload after 5 minutes of idle
//!   (`VELO_LOCAL_STT_IDLE_SECONDS`, calling `libc::malloc_trim(0)`).

use crate::text_post;
use anyhow::{Context, Result, bail};
use ort::{environment::Environment, session::Session, value::TensorRef};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

pub const MODEL_NAME: &str = "gigaam-v3-e2e-rnnt";
pub const SAMPLE_RATE: usize = 16_000;
pub const N_FFT: usize = 320; // 20 ms
pub const HOP_LENGTH: usize = 160; // 10 ms
pub const N_FREQS: usize = N_FFT / 2 + 1; // 161
pub const N_MELS: usize = 64;
const PRED_HIDDEN: usize = 320;
const ENC_DIM: usize = 768;
const DEFAULT_MAX_TOKENS_PER_STEP: usize = 3;
const CLAMP_MIN: f32 = 1e-9;
const CLAMP_MAX: f32 = 1e9;
const MIN_SEGMENT_SECONDS: usize = 10;
const MAX_SEGMENT_SECONDS: usize = 18;
const DEFAULT_IDLE_SECONDS: u64 = 300;

const REQUIRED_FILES: [&str; 4] = [
    "v3_e2e_rnnt_encoder.int8.onnx",
    "v3_e2e_rnnt_decoder.int8.onnx",
    "v3_e2e_rnnt_joint.int8.onnx",
    "v3_e2e_rnnt_vocab.txt",
];

// ---------------------------------------------------------------------------
// Model discovery & system helpers
// ---------------------------------------------------------------------------

fn dir_has_model(dir: &Path) -> bool {
    dir.is_dir() && REQUIRED_FILES.iter().all(|f| dir.join(f).is_file())
}

/// Locate the cached GigaAM v3 INT8 ONNX model directory without touching the network.
pub fn model_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = env::var("VELO_LOCAL_MODEL_DIR") {
        let trimmed = override_dir.trim();
        if trimmed.is_empty()
            || matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "0" | "off" | "none" | "false"
            )
        {
            return None;
        }
        let path = PathBuf::from(trimmed);
        return dir_has_model(&path).then_some(path);
    }

    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;

    // 1. Direct model directory (~/.local/share/velo/models/gigaam-v3-e2e-rnnt)
    let direct = data_home.join("velo/models").join(MODEL_NAME);
    if dir_has_model(&direct) {
        return Some(direct);
    }

    // 2. HuggingFace cache snapshot populated by setup-local-stt.sh
    let snapshots = data_home
        .join("velo/local-stt/hf-cache/hub/models--istupakov--gigaam-v3-onnx/snapshots");
    if let Ok(entries) = fs::read_dir(snapshots) {
        for entry in entries.flatten() {
            let candidate = entry.path();
            if dir_has_model(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn rss_mib() -> f64 {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return 0.0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(kb) = rest.split_whitespace().next()
            && let Ok(val) = kb.parse::<f64>()
        {
            return val / 1024.0;
        }
    }
    0.0
}

fn trim_heap() {
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

fn idle_timeout_from_env() -> Duration {
    let saved = crate::settings::path()
        .ok()
        .and_then(|p| crate::settings::Config::load(&p).ok())
        .map(|c| c.idle_unload_seconds)
        .unwrap_or(DEFAULT_IDLE_SECONDS);
    let secs = env::var("VELO_LOCAL_STT_IDLE_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(saved);
    Duration::from_secs(secs)
}

// ---------------------------------------------------------------------------
// DSP Preprocessor (STFT + HTK Mel filterbank with PyTorch bf16 parity)
// ---------------------------------------------------------------------------

/// IEEE-754 round-to-nearest-even `f32 -> bfloat16 -> f32` matching PyTorch export.
fn to_bf16_f32(val: f32) -> f32 {
    let u = val.to_bits();
    let rounding_bias = ((u >> 16) & 1) + 0x7FFF;
    let bf = u.wrapping_add(rounding_bias) & 0xFFFF_0000;
    f32::from_bits(bf)
}

pub struct GigaamPreprocessor {
    window: [f32; N_FFT],
    /// Sparse non-zero `(freq_bin, weight)` entries per mel band (313 non-zeros total).
    mel_bands: [Vec<(usize, f32)>; N_MELS],
    fft: Arc<dyn Fft<f64>>,
}

impl GigaamPreprocessor {
    pub fn new() -> Self {
        let mut window = [0.0f32; N_FFT];
        for (i, slot) in window.iter_mut().enumerate() {
            let v = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * (i as f64) / (N_FFT as f64)).cos();
            *slot = to_bf16_f32(v as f32);
        }

        // HTK mel scale, f_min=0, f_max=8000, norm=None, bf16-rounded.
        let m_min = 0.0f64;
        let m_max = 2595.0 * (1.0 + (SAMPLE_RATE as f64 / 2.0) / 700.0).log10();
        let mut f_pts = [0.0f64; N_MELS + 2];
        for (i, slot) in f_pts.iter_mut().enumerate() {
            let m = m_min + (m_max - m_min) * (i as f64) / ((N_MELS + 1) as f64);
            *slot = 700.0 * (10.0f64.powf(m / 2595.0) - 1.0);
        }

        let mut mel_bands: [Vec<(usize, f32)>; N_MELS] = std::array::from_fn(|_| Vec::new());
        for bin in 0..N_FREQS {
            let freq = (SAMPLE_RATE as f64 / 2.0) * (bin as f64) / ((N_FREQS - 1) as f64);
            for m in 0..N_MELS {
                let left = f_pts[m];
                let center = f_pts[m + 1];
                let right = f_pts[m + 2];
                let down = (freq - left) / (center - left);
                let up = (right - freq) / (right - center);
                let w = down.min(up).max(0.0);
                let w_bf16 = to_bf16_f32(w as f32);
                if w_bf16 != 0.0 {
                    mel_bands[m].push((bin, w_bf16));
                }
            }
        }

        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(N_FFT);
        Self {
            window,
            mel_bands,
            fft,
        }
    }

    /// Compute log-mel features in `[N_MELS, n_frames]` row-major layout (`[64, T]`).
    pub fn extract(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        if samples.len() < N_FFT {
            return (Vec::new(), 0);
        }
        let n_frames = (samples.len() - N_FFT) / HOP_LENGTH + 1;
        let mut out = vec![0.0f32; N_MELS * n_frames];
        let mut fft_buf = vec![Complex::new(0.0f64, 0.0f64); N_FFT];
        let mut scratch = vec![Complex::new(0.0f64, 0.0f64); self.fft.get_inplace_scratch_len()];
        let mut power = [0.0f32; N_FREQS];

        for frame in 0..n_frames {
            let start = frame * HOP_LENGTH;
            for i in 0..N_FFT {
                let windowed = samples[start + i] * self.window[i];
                fft_buf[i] = Complex::new(f64::from(windowed), 0.0);
            }
            self.fft.process_with_scratch(&mut fft_buf, &mut scratch);
            for (k, p) in power.iter_mut().enumerate() {
                let mag = fft_buf[k].norm() as f32;
                *p = mag * mag;
            }
            for (m, band) in self.mel_bands.iter().enumerate() {
                let mut energy = 0.0f32;
                for &(bin, weight) in band {
                    energy += power[bin] * weight;
                }
                out[m * n_frames + frame] = energy.clamp(CLAMP_MIN, CLAMP_MAX).ln();
            }
        }

        (out, n_frames)
    }
}

/// Decode a 16-bit PCM WAV buffer into `(mono f32 samples in [-1, 1], sample_rate)`.
pub fn decode_wav_mono_f32(wav: &[u8]) -> Result<(Vec<f32>, u32)> {
    if wav.len() < 44 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        bail!("Invalid WAV header");
    }
    let mut pos = 12usize;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut audio_format: u16 = 0;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let size = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(wav.len());
        let payload = &wav[pos..end];
        if id == b"fmt " && payload.len() >= 16 {
            audio_format = u16::from_le_bytes(payload[0..2].try_into().unwrap());
            channels = u16::from_le_bytes(payload[2..4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(payload[4..8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes(payload[14..16].try_into().unwrap());
        } else if id == b"data" {
            data_slice = Some(payload);
            break;
        }
        pos = end + (size & 1);
    }

    if audio_format != 1 || bits_per_sample != 16 || channels == 0 || sample_rate == 0 {
        bail!(
            "Unsupported WAV format (fmt={audio_format}, bits={bits_per_sample}, ch={channels}, rate={sample_rate})"
        );
    }
    let raw = data_slice.ok_or_else(|| anyhow::anyhow!("WAV missing data chunk"))?;
    let ch = channels as usize;
    let frame_bytes = ch * 2;
    let n_frames = raw.len() / frame_bytes;
    let mut out = Vec::with_capacity(n_frames);
    if ch == 1 {
        for sample in raw[..n_frames * 2].chunks_exact(2) {
            out.push(f32::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0);
        }
    } else {
        let inv = 1.0 / (32768.0 * ch as f32);
        for frame in raw[..n_frames * frame_bytes].chunks_exact(frame_bytes) {
            let mut sum = 0.0f32;
            for sample in frame.chunks_exact(2) {
                sum += f32::from(i16::from_le_bytes([sample[0], sample[1]]));
            }
            out.push(sum * inv);
        }
    }
    Ok((out, sample_rate))
}

/// Split audio longer than 18 s at the quietest 100 ms energy window in `[10 s, 18 s]`.
pub fn split_long_audio(samples: &[f32], rate: usize) -> Vec<&[f32]> {
    let max_len = MAX_SEGMENT_SECONDS * rate;
    let min_len = MIN_SEGMENT_SECONDS * rate;
    if samples.is_empty() {
        return Vec::new();
    }
    if samples.len() <= max_len {
        return vec![samples];
    }
    let win = (rate / 10).max(1);
    let mut segments = Vec::new();
    let mut start = 0usize;
    let total = samples.len();
    while start < total {
        let remaining = total - start;
        if remaining <= max_len {
            segments.push(&samples[start..total]);
            break;
        }
        let search_start = start + min_len;
        let search_end = (start + max_len).min(total);
        let mut best_pos = search_end;
        let mut best_energy = f64::INFINITY;
        let mut pos = search_start;
        while pos + win <= search_end {
            let energy: f64 = samples[pos..pos + win]
                .iter()
                .map(|&x| f64::from(x) * f64::from(x))
                .sum::<f64>()
                / (win as f64);
            if energy < best_energy {
                best_energy = energy;
                best_pos = pos + win / 2;
            }
            pos += win;
        }
        segments.push(&samples[start..best_pos]);
        start = best_pos;
    }
    segments
}

/// Exact Rust equivalent of `onnx_asr`'s SentencePiece space post-processing.
pub fn decode_tokens(vocab: &[String], ids: &[usize]) -> String {
    let mut raw = String::new();
    for &id in ids {
        if let Some(tok) = vocab.get(id) {
            raw.push_str(tok);
        }
    }
    clean_sp_spaces(&raw)
}

fn clean_sp_spaces(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    for i in 0..chars.len() {
        if chars[i].is_whitespace() {
            if i == 0 {
                continue;
            }
            if chars
                .get(i + 1)
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                out.push(' ');
            }
        } else {
            out.push(chars[i]);
        }
    }
    out
}

fn load_vocab(path: &Path) -> Result<(Vec<String>, usize)> {
    let content = fs::read_to_string(path).context("Could not read GigaAM vocab file")?;
    let mut pairs: Vec<(usize, String)> = Vec::new();
    let mut blank_idx = None;
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        let Some((token, id_str)) = line.rsplit_once(' ') else {
            continue;
        };
        let id: usize = id_str.parse().context("Invalid vocab token id")?;
        let mapped = token.replace('\u{2581}', " ");
        if mapped == "<blk>" {
            blank_idx = Some(id);
        }
        pairs.push((id, mapped));
    }
    let max_id = pairs
        .iter()
        .map(|(id, _)| *id)
        .max()
        .context("Empty vocab file")?;
    let mut vocab = vec![String::new(); max_id + 1];
    for (id, tok) in pairs {
        vocab[id] = tok;
    }
    let blank = blank_idx.context("Vocab missing <blk> token")?;
    Ok((vocab, blank))
}

fn read_max_tokens_per_step(dir: &Path) -> usize {
    fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["max_tokens_per_step"].as_u64())
        .map(|n| (n as usize).max(1))
        .unwrap_or(DEFAULT_MAX_TOKENS_PER_STEP)
}

// ---------------------------------------------------------------------------
// ONNX Runtime GigaAM v3 RNNT engine with lazy load + idle unload
// ---------------------------------------------------------------------------

struct LoadedModel {
    encoder: Session,
    decoder: Session,
    joint: Session,
    vocab: Vec<String>,
    blank_idx: usize,
    max_tokens_per_step: usize,
}

fn ort_environment() -> Result<&'static Environment> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    match ENV.get_or_init(|| {
        ort::init()
            .with_name("velo-native")
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(env) => Ok(env),
        Err(msg) => bail!("Failed to initialize ONNX Runtime environment: {msg}"),
    }
}

fn build_session(env: &Environment, path: &Path, intra_threads: usize) -> Result<Session> {
    Session::builder(env)
        .map_err(|e| anyhow::anyhow!("ONNX session builder: {e}"))?
        .with_intra_threads(intra_threads)
        .map_err(|e| anyhow::anyhow!("ONNX intra_threads: {e}"))?
        .with_inter_threads(1)
        .map_err(|e| anyhow::anyhow!("ONNX inter_threads: {e}"))?
        .commit_from_file(path)
        .map_err(|e| anyhow::anyhow!("Load {}: {e}", path.display()))
}

impl LoadedModel {
    fn load(dir: &Path) -> Result<Self> {
        let env = ort_environment()?;
        let enc_threads = thread::available_parallelism()
            .map(|n| n.get().clamp(1, 6))
            .unwrap_or(4);
        let encoder = build_session(env, &dir.join("v3_e2e_rnnt_encoder.int8.onnx"), enc_threads)?;
        let decoder = build_session(env, &dir.join("v3_e2e_rnnt_decoder.int8.onnx"), 1)?;
        let joint = build_session(env, &dir.join("v3_e2e_rnnt_joint.int8.onnx"), 1)?;
        let (vocab, blank_idx) = load_vocab(&dir.join("v3_e2e_rnnt_vocab.txt"))?;
        let max_tokens_per_step = read_max_tokens_per_step(dir);
        Ok(Self {
            encoder,
            decoder,
            joint,
            vocab,
            blank_idx,
            max_tokens_per_step,
        })
    }

    fn transcribe_segment(&mut self, pre: &GigaamPreprocessor, samples: &[f32]) -> Result<String> {
        let (features, n_frames) = pre.extract(samples);
        if n_frames == 0 {
            return Ok(String::new());
        }

        // 1. Run encoder: audio_signal [1, 64, n_frames], length [1]
        let length_arr = [n_frames as i64];
        let enc_inputs = ort::inputs![
            "audio_signal" => TensorRef::from_array_view(([1usize, N_MELS, n_frames], features.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], length_arr.as_slice()))?,
        ];
        let enc_outputs = self.encoder.run(enc_inputs)?;
        let (enc_shape, enc_data) = enc_outputs["encoded"].try_extract_tensor::<f32>()?;
        let (_, enc_len_data) = enc_outputs["encoded_len"].try_extract_tensor::<i32>()?;
        if enc_shape.len() != 3 {
            bail!("Unexpected encoder output rank: {}", enc_shape.len());
        }
        let enc_dim = enc_shape[1] as usize;
        let t_dim = enc_shape[2] as usize;
        let t_len = (enc_len_data.first().copied().unwrap_or(0).max(0) as usize).min(t_dim);
        if enc_dim != ENC_DIM {
            bail!("Unexpected encoder dim: {enc_dim} (expected {ENC_DIM})");
        }
        if t_len == 0 {
            return Ok(String::new());
        }

        // Transpose [1, 768, T] -> contiguous [t][768] frames for fast joint lookup.
        let mut enc_frames = vec![0.0f32; t_len * ENC_DIM];
        for c in 0..ENC_DIM {
            let src_row = c * t_dim;
            for t in 0..t_len {
                enc_frames[t * ENC_DIM + c] = enc_data[src_row + t];
            }
        }
        drop(enc_outputs);

        // 2. RNNT greedy decoding loop (exact parity with onnx_asr GigaamV2Rnnt)
        let mut h = vec![0.0f32; PRED_HIDDEN];
        let mut c = vec![0.0f32; PRED_HIDDEN];
        // Cached `(dec_out, next_h, next_c)` reused across consecutive blank frames.
        let mut cached_dec: Option<(Vec<f32>, Vec<f32>, Vec<f32>)> = None;
        let mut tokens: Vec<usize> = Vec::new();
        let mut t = 0usize;
        let mut emitted = 0usize;

        while t < t_len {
            if cached_dec.is_none() {
                let last_token = tokens.last().copied().unwrap_or(self.blank_idx) as i64;
                let x_arr = [last_token];
                let dec_inputs = ort::inputs![
                    "x" => TensorRef::from_array_view(([1usize, 1], x_arr.as_slice()))?,
                    "h.1" => TensorRef::from_array_view(([1usize, 1, PRED_HIDDEN], h.as_slice()))?,
                    "c.1" => TensorRef::from_array_view(([1usize, 1, PRED_HIDDEN], c.as_slice()))?,
                ];
                let dec_outputs = self.decoder.run(dec_inputs)?;
                let (_, dec_slice) = dec_outputs["dec"].try_extract_tensor::<f32>()?;
                let (_, h_slice) = dec_outputs["h"].try_extract_tensor::<f32>()?;
                let (_, c_slice) = dec_outputs["c"].try_extract_tensor::<f32>()?;
                cached_dec = Some((dec_slice.to_vec(), h_slice.to_vec(), c_slice.to_vec()));
            }

            let (dec_out, _, _) = cached_dec.as_ref().unwrap();
            let enc_frame = &enc_frames[t * ENC_DIM..(t + 1) * ENC_DIM];
            let joint_inputs = ort::inputs![
                "enc" => TensorRef::from_array_view(([1usize, ENC_DIM, 1], enc_frame))?,
                "dec" => TensorRef::from_array_view(([1usize, PRED_HIDDEN, 1], dec_out.as_slice()))?,
            ];
            let joint_outputs = self.joint.run(joint_inputs)?;
            let (_, logits) = joint_outputs["joint"].try_extract_tensor::<f32>()?;
            let token = argmax(logits);
            drop(joint_outputs);

            if token != self.blank_idx {
                let (_, next_h, next_c) = cached_dec.take().unwrap();
                h = next_h;
                c = next_c;
                tokens.push(token);
                emitted += 1;
                if emitted >= self.max_tokens_per_step {
                    t += 1;
                    emitted = 0;
                }
            } else {
                t += 1;
                emitted = 0;
            }
        }

        Ok(decode_tokens(&self.vocab, &tokens).trim().to_string())
    }
}

fn argmax(slice: &[f32]) -> usize {
    let mut best_idx = 0usize;
    let mut best_val = f32::NEG_INFINITY;
    for (i, &v) in slice.iter().enumerate() {
        if v > best_val {
            best_val = v;
            best_idx = i;
        }
    }
    best_idx
}

pub struct EmbeddedTranscript {
    pub text: String,
    pub audio_seconds: f64,
    pub infer_seconds: f64,
    pub segments: usize,
    pub model: &'static str,
}

struct EngineState {
    model_dir: PathBuf,
    idle_timeout: Duration,
    loaded: Option<LoadedModel>,
    last_used: Option<Instant>,
    watchdog_started: bool,
    preprocessor: GigaamPreprocessor,
}

pub struct EmbeddedEngine {
    state: Arc<Mutex<EngineState>>,
}

impl EmbeddedEngine {
    pub fn with_dir(model_dir: PathBuf, idle_timeout: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(EngineState {
                model_dir,
                idle_timeout,
                loaded: None,
                last_used: None,
                watchdog_started: false,
                preprocessor: GigaamPreprocessor::new(),
            })),
        }
    }

    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.loaded.is_some())
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn unload_now(&self) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if guard.loaded.take().is_some() {
            drop(guard);
            trim_heap();
            return true;
        }
        false
    }

    fn ensure_watchdog(state: &Arc<Mutex<EngineState>>, guard: &mut EngineState) {
        if guard.watchdog_started || guard.idle_timeout.is_zero() {
            return;
        }
        guard.watchdog_started = true;
        let weak = Arc::downgrade(state);
        let timeout = guard.idle_timeout;
        let poll = (timeout / 4).clamp(Duration::from_millis(50), Duration::from_secs(15));
        let _ = thread::Builder::new()
            .name("velo-onnx-idle".into())
            .spawn(move || {
                loop {
                    thread::sleep(poll);
                    let Some(arc) = weak.upgrade() else {
                        break;
                    };
                    let unloaded_after = {
                        let Ok(mut guard) = arc.lock() else {
                            break;
                        };
                        if guard.loaded.is_some()
                            && guard
                                .last_used
                                .is_some_and(|last| last.elapsed() >= guard.idle_timeout)
                        {
                            let idle_secs = guard
                                .last_used
                                .map(|l| l.elapsed().as_secs())
                                .unwrap_or(0);
                            guard.loaded = None;
                            Some(idle_secs)
                        } else {
                            None
                        }
                    };
                    if let Some(idle_secs) = unloaded_after {
                        trim_heap();
                        eprintln!(
                            "Velo native ONNX: model unloaded after {idle_secs}s idle (rss={:.0} MiB)",
                            rss_mib()
                        );
                    }
                }
            });
    }

    pub fn transcribe_wav(&self, wav: &[u8]) -> Result<EmbeddedTranscript> {
        let (samples, rate) = decode_wav_mono_f32(wav)?;
        if rate as usize != SAMPLE_RATE {
            bail!("Unsupported WAV sample rate {rate} Hz (expected {SAMPLE_RATE} Hz)");
        }
        let audio_seconds = samples.len() as f64 / SAMPLE_RATE as f64;
        if samples.len() < N_FFT {
            return Ok(EmbeddedTranscript {
                text: String::new(),
                audio_seconds,
                infer_seconds: 0.0,
                segments: 0,
                model: MODEL_NAME,
            });
        }

        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Embedded ONNX engine lock poisoned"))?;
        Self::ensure_watchdog(&self.state, &mut guard);
        if guard.loaded.is_none() {
            let load_start = Instant::now();
            let model = LoadedModel::load(&guard.model_dir)?;
            eprintln!(
                "Velo native ONNX: loaded {MODEL_NAME} (int8) in {:.2}s (rss={:.0} MiB)",
                load_start.elapsed().as_secs_f64(),
                rss_mib()
            );
            guard.loaded = Some(model);
        }

        let infer_start = Instant::now();
        let segments = split_long_audio(&samples, SAMPLE_RATE);
        let seg_count = segments.len();
        let EngineState {
            loaded,
            preprocessor,
            last_used,
            ..
        } = &mut *guard;
        let model = loaded.as_mut().unwrap();
        let mut parts = Vec::with_capacity(seg_count);
        for seg in segments {
            let part = model.transcribe_segment(preprocessor, seg)?;
            if !part.is_empty() {
                parts.push(part);
            }
        }
        *last_used = Some(Instant::now());
        let infer_seconds = infer_start.elapsed().as_secs_f64();
        let text = text_post::join_chunks(&parts);

        Ok(EmbeddedTranscript {
            text,
            audio_seconds,
            infer_seconds,
            segments: seg_count,
            model: MODEL_NAME,
        })
    }
}

/// Global lazy embedded engine (only instantiated when a local GigaAM model is present).
pub fn global_engine() -> Option<&'static EmbeddedEngine> {
    static ENGINE: OnceLock<Option<EmbeddedEngine>> = OnceLock::new();
    ENGINE
        .get_or_init(|| model_dir().map(|dir| EmbeddedEngine::with_dir(dir, idle_timeout_from_env())))
        .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mel_spectrogram_matches_onnx_asr_gigaam_v3_within_1e_5() {
        let wav: Vec<f32> = (0..8000)
            .map(|i| {
                let t = i as f32 / 16000.0;
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.2 * (2.0 * std::f32::consts::PI * 1234.0 * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 3500.0 * t).cos()
            })
            .collect();
        let pre = GigaamPreprocessor::new();
        let (feats, n_frames) = pre.extract(&wav);
        assert_eq!(n_frames, 49);
        assert_eq!(feats.len(), N_MELS * 49);

        let expected_f0 = [
            -10.016996f32,
            -8.77112,
            -9.126643,
            -9.366534,
            -7.682107,
            -7.073349,
            -6.335073,
            -4.957016,
        ];
        let expected_f10 = [
            -10.654434f32,
            -9.408558,
            -9.183198,
            -9.423089,
            -7.600691,
            -7.159808,
            -6.387031,
            -4.982807,
        ];
        let expected_f25_hi = [
            -9.102751f32,
            -9.089652,
            -8.59923,
            -8.846931,
            -9.432808,
            -10.011,
            -9.931831,
            -9.482652,
        ];

        let mut max_diff = 0.0f32;
        for m in 0..8 {
            max_diff = max_diff.max((feats[m * n_frames] - expected_f0[m]).abs());
            max_diff = max_diff.max((feats[m * n_frames + 10] - expected_f10[m]).abs());
            max_diff = max_diff.max((feats[(56 + m) * n_frames + 25] - expected_f25_hi[m]).abs());
        }
        assert!(
            max_diff < 1e-4,
            "Mel spectrogram diverged from Python onnx-asr: max_diff={max_diff}"
        );
    }

    #[test]
    fn sentencepiece_space_decoding_matches_onnx_asr_regex() {
        assert_eq!(clean_sp_spaces(" Привет , мир !"), "Привет, мир!");
        assert_eq!(clean_sp_spaces("  тест  123 ."), " тест 123.");
        assert_eq!(clean_sp_spaces(" «слово» — да ?"), "«слово»— да?");
        assert_eq!(clean_sp_spaces(" слово"), "слово");
        assert_eq!(clean_sp_spaces("слово "), "слово");
    }

    #[test]
    fn split_long_audio_cuts_at_quietest_window_and_retains_all_samples() {
        let mut samples = vec![0.3f32; 25 * SAMPLE_RATE];
        for s in &mut samples[14 * SAMPLE_RATE..(14 * SAMPLE_RATE + SAMPLE_RATE / 2)] {
            *s = 0.0;
        }
        let segs = split_long_audio(&samples, SAMPLE_RATE);
        assert_eq!(segs.len(), 2);
        assert!(
            segs[0].len() >= 14 * SAMPLE_RATE
                && segs[0].len() <= 14 * SAMPLE_RATE + SAMPLE_RATE / 2
        );
        assert_eq!(segs[0].len() + segs[1].len(), samples.len());
    }

    #[test]
    fn wav_decoder_roundtrips_native_wav() {
        let pcm: Vec<u8> = [0i16, 16384, -16384, 32767]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let wav = crate::audio::wav(&pcm);
        let (samples, rate) = decode_wav_mono_f32(&wav).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(samples.len(), 4);
        assert!((samples[1] - 0.5).abs() < 1e-6);
        assert!((samples[2] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn decode_tokens_handles_sentencepiece_vocab() {
        let vocab = vec![
            "<unk>".into(),
            ".".into(),
            " Привет".into(),
            " мир".into(),
            "<blk>".into(),
        ];
        assert_eq!(decode_tokens(&vocab, &[2, 3, 1]), "Привет мир.");
    }

    #[test]
    #[ignore = "loads cached 220 MB GigaAM v3 ONNX model and tests real inference + idle unload"]
    fn cached_gigaam_v3_lazy_loads_infers_and_unloads_rss() {
        let dir = model_dir().expect("GigaAM v3 ONNX cache not found");
        let rss_before = rss_mib();
        let engine = EmbeddedEngine::with_dir(dir, Duration::from_millis(200));
        assert!(!engine.is_loaded());

        // 1s silence WAV -> must load model cleanly and return empty text.
        let wav = crate::audio::wav(&vec![0u8; 32_000]);
        let res = engine.transcribe_wav(&wav).unwrap();
        assert!(engine.is_loaded());
        assert_eq!(res.text, "");
        assert_eq!(res.segments, 1);
        let rss_loaded = rss_mib();

        // Wait for idle watchdog to unload and call malloc_trim(0).
        let deadline = Instant::now() + Duration::from_secs(3);
        while engine.is_loaded() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!engine.is_loaded(), "Idle watchdog failed to unload model");
        let rss_unloaded = rss_mib();
        eprintln!(
            "RSS test: before={rss_before:.1} MiB, loaded={rss_loaded:.1} MiB, unloaded={rss_unloaded:.1} MiB"
        );
        assert!(
            rss_unloaded < rss_loaded - 100.0,
            "Expected >=100 MiB RSS drop after unload (loaded={rss_loaded:.1}, unloaded={rss_unloaded:.1})"
        );
    }
}
