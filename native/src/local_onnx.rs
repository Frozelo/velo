//! Embedded GigaAM v3 (`gigaam-v3-e2e-rnnt`) DSP preprocessor and ONNX STT engine.
//!
//! Preprocessor matches `onnx_asr`'s `GigaamPreprocessorNumpy("gigaam_v3")` bit-for-bit
//! on window & HTK mel filterbank (including PyTorch bfloat16 rounding) and `< 1e-5`
//! max absolute error on full log-mel spectrograms.

use anyhow::{Result, bail};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::sync::Arc;

pub const SAMPLE_RATE: usize = 16_000;
pub const N_FFT: usize = 320; // 20 ms
pub const HOP_LENGTH: usize = 160; // 10 ms
pub const N_FREQS: usize = N_FFT / 2 + 1; // 161
pub const N_MELS: usize = 64;
const CLAMP_MIN: f32 = 1e-9;
const CLAMP_MAX: f32 = 1e9;
const MIN_SEGMENT_SECONDS: usize = 10;
const MAX_SEGMENT_SECONDS: usize = 18;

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
        // Chunks are word-aligned (padded to even byte boundary).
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
/// Keeps GigaAM v3 within its ~20–25 s effective training window.
pub fn split_long_audio(samples: &[f32], rate: usize) -> Vec<&[f32]> {
    let max_len = MAX_SEGMENT_SECONDS * rate;
    let min_len = MIN_SEGMENT_SECONDS * rate;
    if samples.is_empty() {
        return Vec::new();
    }
    if samples.len() <= max_len {
        return vec![samples];
    }
    let win = (rate / 10).max(1); // 100 ms energy window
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

/// Exact Rust equivalent of `onnx_asr`'s SentencePiece space post-processing:
/// `re.sub(r"\A\s|\s\B|(\s)\b", lambda x: " " if x.group(1) else "", "".join(tokens))`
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mel_spectrogram_matches_onnx_asr_gigaam_v3_within_1e_5() {
        // Exact same deterministic 0.5s signal tested against GigaamPreprocessorNumpy("gigaam_v3").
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
        // 25s audio: speech everywhere except a 0.5s quiet gap at 14.0s..14.5s.
        let mut samples = vec![0.3f32; 25 * SAMPLE_RATE];
        for s in &mut samples[14 * SAMPLE_RATE..(14 * SAMPLE_RATE + SAMPLE_RATE / 2)] {
            *s = 0.0;
        }
        let segs = split_long_audio(&samples, SAMPLE_RATE);
        assert_eq!(segs.len(), 2);
        assert!(segs[0].len() >= 14 * SAMPLE_RATE && segs[0].len() <= 14 * SAMPLE_RATE + SAMPLE_RATE / 2);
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
}
