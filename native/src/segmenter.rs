//! Pause-aware boundaries for mono signed 16-bit, 16 kHz PCM (`pause-v1`).

pub const RATE: usize = 16_000;
/// 20 ms frame at 16 kHz mono S16LE (640 bytes).
pub const FRAME: usize = RATE * 2 / 50;
/// Minimum chunk size before splitting on a quiet interval (4 seconds).
pub const MIN_BYTES: usize = RATE * 2 * 4;
/// Maximum chunk size before forcing a hard boundary (7 seconds).
pub const MAX_BYTES: usize = RATE * 2 * 7;
/// Minimum duration for a non-trivial speech clip (200 ms).
pub const MIN_SPEECH_BYTES: usize = RATE * 2 / 5;
/// Consecutive quiet 20 ms frames needed to split (240 ms).
pub const QUIET_FRAMES: usize = 12;
/// RMS threshold separating speech from pause silence (in S16LE units).
pub const RMS_THRESHOLD: f64 = 30.0;
/// RMS ceiling for recognizing a short empty tail as a key-release click.
pub const TAIL_CLICK_RMS_THRESHOLD: f64 = 45.0;

#[derive(Debug, Default)]
pub struct Segmenter {
    buffer: Vec<u8>,
    scanned: usize,
    quiet: usize,
}

impl Segmenter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(data);
        let mut chunks = Vec::new();
        let threshold_sq = RMS_THRESHOLD * RMS_THRESHOLD;
        while self.scanned + FRAME <= self.buffer.len() {
            let frame = &self.buffer[self.scanned..self.scanned + FRAME];
            if mean_square(frame) < threshold_sq {
                self.quiet += 1;
            } else {
                self.quiet = 0;
            }
            self.scanned += FRAME;
            let boundary = if self.scanned >= MIN_BYTES && self.quiet >= QUIET_FRAMES {
                // Split in the middle of the quiet interval; retain every sample.
                Some(MIN_BYTES.max(self.scanned - (self.quiet * FRAME) / 2))
            } else if self.scanned >= MAX_BYTES {
                Some(MAX_BYTES)
            } else {
                None
            };
            if let Some(boundary) = boundary {
                let chunk: Vec<u8> = self.buffer.drain(..boundary).collect();
                chunks.push(chunk);
                self.scanned = 0;
                self.quiet = 0;
            }
        }
        chunks
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let usable = self.buffer.len() / 2 * 2;
        let tail = self.buffer[..usable].to_vec();
        self.buffer.clear();
        self.scanned = 0;
        self.quiet = 0;
        tail
    }
}

fn mean_square(pcm: &[u8]) -> f64 {
    let usable = pcm.len() / 2 * 2;
    if usable == 0 {
        return 0.0;
    }
    let sum_sq: f64 = pcm[..usable]
        .chunks_exact(2)
        .map(|b| {
            let s = f64::from(i16::from_le_bytes([b[0], b[1]]));
            s * s
        })
        .sum();
    sum_sq / (usable / 2) as f64
}

/// Whole-buffer RMS in signed 16-bit PCM units.
pub fn rms(pcm: &[u8]) -> f64 {
    mean_square(pcm).sqrt()
}

/// True when every 20 ms frame is below the pause RMS threshold.
/// Isolated noise spikes whose frame RMS stays under 30 still count as quiet.
pub fn is_quiet(pcm: &[u8]) -> bool {
    if pcm.is_empty() || !pcm.len().is_multiple_of(2) {
        return false;
    }
    let threshold_sq = RMS_THRESHOLD * RMS_THRESHOLD;
    for frame in pcm.chunks(FRAME) {
        if mean_square(frame) >= threshold_sq {
            return false;
        }
    }
    true
}

/// True when a recording is too short or purely silent and should be skipped
/// without sending an API request or reporting an error.
pub fn is_trivial_press(
    total_bytes: usize,
    audible_chunks: bool,
    tail: &[u8],
    had_chunks: bool,
) -> bool {
    let tail_quiet = tail.is_empty() || is_quiet(tail);
    !audible_chunks && tail_quiet && (total_bytes < MIN_SPEECH_BYTES || !had_chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_pcm(amplitude: i16, seconds: f64) -> Vec<u8> {
        let samples = (RATE as f64 * seconds) as usize;
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let v = if i % 2 == 0 { amplitude } else { -amplitude };
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn silence_pcm(seconds: f64) -> Vec<u8> {
        vec![0u8; (RATE as f64 * seconds) as usize * 2]
    }

    #[test]
    fn splits_in_middle_of_quiet_interval_and_retains_every_sample() {
        let mut pcm = tone_pcm(3000, 4.5);
        pcm.extend_from_slice(&silence_pcm(0.30));
        pcm.extend_from_slice(&tone_pcm(2500, 1.0));

        let mut seg = Segmenter::new();
        let mut chunks = Vec::new();
        for piece in pcm.chunks(8192) {
            chunks.extend(seg.feed(piece));
        }
        let tail = seg.finish();
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].len() >= MIN_BYTES);
        assert!(chunks[0].len() < MAX_BYTES);
        let mut reconstructed = chunks.concat();
        reconstructed.extend_from_slice(&tail);
        assert_eq!(reconstructed, pcm);
    }

    #[test]
    fn forces_split_at_max_bytes_during_continuous_speech() {
        let pcm = tone_pcm(3000, 8.0);
        let mut seg = Segmenter::new();
        let mut chunks = Vec::new();
        for piece in pcm.chunks(4096) {
            chunks.extend(seg.feed(piece));
        }
        let tail = seg.finish();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), MAX_BYTES);
        assert_eq!(chunks[0].len() + tail.len(), pcm.len());
    }

    #[test]
    fn finish_truncates_odd_byte_and_resets_state() {
        let mut seg = Segmenter::new();
        assert!(seg.feed(&[1, 2, 3, 4, 5]).is_empty());
        assert_eq!(seg.finish(), vec![1, 2, 3, 4]);
        assert!(seg.finish().is_empty());
    }

    #[test]
    fn rms_and_is_quiet_match_python_thresholds() {
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(rms(&[0u8; 1000]), 0.0);
        assert!((rms(&tone_pcm(3000, 0.1)) - 3000.0).abs() < 1e-6);

        assert!(!is_quiet(&[]));
        assert!(!is_quiet(&[0u8; 3]));
        assert!(is_quiet(&vec![0u8; 1000]));

        // Isolated 70-amplitude sample inside 20ms frame has frame RMS ~3.9 (< 30) -> quiet.
        let mut noisy_silence = vec![0u8; 14_400];
        noisy_silence[100..102].copy_from_slice(&70i16.to_le_bytes());
        assert!(is_quiet(&noisy_silence));

        // Audible tone -> not quiet.
        assert!(!is_quiet(&tone_pcm(100, 0.1)));
    }

    #[test]
    fn trivial_press_skips_short_and_silent_recordings_only() {
        // Short silent tap (<200ms) -> trivial
        assert!(is_trivial_press(2676, false, &vec![0u8; 2676], false));
        // Longer purely silent clip with no audible chunks -> trivial
        assert!(is_trivial_press(32_000, false, &vec![0u8; 32_000], false));
        // Empty capture -> trivial
        assert!(is_trivial_press(0, false, &[], false));
        // Audible speech in tail -> not trivial
        let speech = tone_pcm(2000, 0.5);
        assert!(!is_trivial_press(speech.len(), false, &speech, false));
        // Audible earlier chunk + silent tail -> not trivial
        assert!(!is_trivial_press(150_000, true, &vec![0u8; 8000], true));
    }
}
