use anyhow::{Context, Result, bail};
use pipewire as pw;
use pw::{properties::properties, spa};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub const RATE: u32 = 16_000;
/// 10-minute cap keeps long hands-free dictations bounded without cutting off normal speech.
pub const MAX_BYTES: usize = RATE as usize * 2 * 600;
pub const MAX_WAV_BYTES: usize = MAX_BYTES + 44;

/// Recovery accepts the exact bounded WAV format produced by native capture.
pub fn validate_wav(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 46 || bytes.len() > MAX_WAV_BYTES || !(bytes.len() - 44).is_multiple_of(2) {
        bail!("Повреждённая или слишком длинная аудиозапись");
    }
    let mut header = wav(&[]);
    header[4..8].copy_from_slice(&((bytes.len() - 8) as u32).to_le_bytes());
    header[40..44].copy_from_slice(&((bytes.len() - 44) as u32).to_le_bytes());
    if bytes[..44] != header {
        bail!("Неподдерживаемый формат сохранённой аудиозаписи");
    }
    Ok(())
}

/// Map raw S16LE RMS to a perceptually smooth `[0.0, 1.0]` voice level for the capsule UI.
pub fn normalize_voice_level(rms: f64) -> f32 {
    let floor = crate::segmenter::RMS_THRESHOLD;
    if rms <= floor {
        return 0.0;
    }
    let ceiling = 6000.0;
    ((rms / floor).ln() / (ceiling / floor).ln()).clamp(0.0, 1.0) as f32
}

/// Native PipeWire streaming capture into an `mpsc::Sender<Vec<u8>>`.
/// Returns total PCM bytes captured; does not treat short recordings as errors so
/// callers can silently discard trivial presses.
pub fn capture_stream(
    stop: Arc<AtomicBool>,
    limit: Duration,
    tx: mpsc::Sender<Vec<u8>>,
) -> Result<usize> {
    capture_stream_with_level(stop, limit, tx, None)
}

pub fn capture_stream_with_level(
    stop: Arc<AtomicBool>,
    limit: Duration,
    tx: mpsc::Sender<Vec<u8>>,
    level: Option<Arc<AtomicU32>>,
) -> Result<usize> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "Velo native microphone",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
        },
    )?;
    let total = Rc::new(Cell::new(0usize));
    let closed = Rc::new(Cell::new(false));
    let problem = Rc::new(RefCell::new(None::<String>));
    let captured_bytes = total.clone();
    let receiver_closed = closed.clone();
    let failure = problem.clone();
    let format_failure = problem.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _, state| {
            if let pw::stream::StreamState::Error(error) = state {
                *failure.borrow_mut() = Some(error.to_string());
            }
        })
        .param_changed(move |_, _, id, pod| {
            if id == spa::param::ParamType::Format.as_raw()
                && let Some(pod) = pod
            {
                let mut info = spa::param::audio::AudioInfoRaw::new();
                if info.parse(pod).is_err()
                    || info.rate() != RATE
                    || info.channels() != 1
                    || info.format() != spa::param::audio::AudioFormat::S16LE
                {
                    *format_failure.borrow_mut() =
                        Some("PipeWire negotiated an unexpected audio format".into());
                }
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            if let Some(bytes) = data.data() {
                let end = offset.saturating_add(size).min(bytes.len());
                if offset < end {
                    let already = captured_bytes.get();
                    let count = (end - offset).min(MAX_BYTES.saturating_sub(already));
                    if count > 0 {
                        let slice = &bytes[offset..offset + count];
                        if let Some(level_atom) = &level {
                            let norm = normalize_voice_level(crate::segmenter::rms(slice));
                            level_atom.store(norm.to_bits(), Ordering::Relaxed);
                        }
                        if tx.send(slice.to_vec()).is_ok() {
                            captured_bytes.set(already + count);
                        } else {
                            receiver_closed.set(true);
                        }
                    }
                }
            }
        })
        .register()?;
    let mut format = spa::param::audio::AudioInfoRaw::new();
    format.set_format(spa::param::audio::AudioFormat::S16LE);
    format.set_rate(RATE);
    format.set_channels(1);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: format.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .context("Serialize PipeWire audio format")?
    .0
    .into_inner();
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [spa::pod::Pod::from_bytes(&bytes).context("PipeWire format")?],
    )?;
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed)
        && !closed.get()
        && started.elapsed() < limit
        && total.get() < MAX_BYTES
    {
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(40)));
        if let Some(error) = problem.borrow_mut().take() {
            bail!("PipeWire: {error}")
        }
    }
    stream.disconnect()?;
    Ok(total.get())
}

/// Native PipeWire capture into a single buffer (used by `--capture-test`).
pub fn capture(stop: Arc<AtomicBool>, limit: Duration) -> Result<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let collector = std::thread::spawn(move || {
        let mut pcm = Vec::with_capacity(RATE as usize * 2 * 10);
        while let Ok(chunk) = rx.recv() {
            pcm.extend_from_slice(&chunk);
        }
        pcm
    });
    let capture_result = capture_stream(stop, limit, tx);
    let mut result = collector.join().unwrap_or_default();
    capture_result?;
    result.truncate(result.len() / 2 * 2);
    if result.len() < crate::segmenter::MIN_SPEECH_BYTES {
        bail!("Recording too short or no microphone data")
    }
    Ok(result)
}

pub fn wav(pcm: &[u8]) -> Vec<u8> {
    let n = pcm.len() as u32;
    let mut out = Vec::with_capacity(pcm.len() + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + n).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn wav_header_matches_pcm() {
        let wav = super::wav(&vec![0; 32000]);
        assert_eq!(wav.len(), 32044);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 32000);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16000);
    }

    #[test]
    fn voice_level_normalization_is_silent_below_threshold_and_monotonic() {
        assert_eq!(super::normalize_voice_level(0.0), 0.0);
        assert_eq!(super::normalize_voice_level(30.0), 0.0);
        let soft = super::normalize_voice_level(150.0);
        let normal = super::normalize_voice_level(1200.0);
        let loud = super::normalize_voice_level(8000.0);
        assert!(soft > 0.0 && soft < normal);
        assert!(normal < loud);
        assert_eq!(loud, 1.0);
    }
}
