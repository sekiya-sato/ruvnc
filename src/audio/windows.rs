use super::{FRAMES, JitterBuffer, MAX_PAYLOAD, Packet, SAMPLES};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

type Queue = Arc<Mutex<JitterBuffer>>;
const PERIOD: Duration = Duration::from_millis(20);
const POLL: Duration = Duration::from_millis(4);

pub(super) struct Com;
impl Com {
    pub(super) fn start() -> io::Result<Self> {
        wasapi::initialize_mta().ok().map_err(io::Error::other)?;
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            wasapi::deinitialize();
        }
    }
}

struct Endpoint {
    devices: DeviceEnumerator,
    id: String,
    checked: Instant,
    client: AudioClient,
}

impl Endpoint {
    fn open(direction: Direction) -> io::Result<Self> {
        let devices = DeviceEnumerator::new().map_err(io::Error::other)?;
        let device = devices
            .get_default_device(Direction::Render)
            .map_err(io::Error::other)?;
        let id = device.get_id().map_err(io::Error::other)?;
        let mut client = device.get_iaudioclient().map_err(io::Error::other)?;
        let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
        client
            .initialize_client(
                &format,
                direction,
                StreamMode::PollingShared {
                    autoconvert: true,
                    buffer_duration_hns: 400_000,
                },
                None,
            )
            .map_err(io::Error::other)?;
        Ok(Self {
            devices,
            id,
            checked: Instant::now(),
            client,
        })
    }

    fn check_default(&mut self) -> io::Result<()> {
        if self.checked.elapsed() < Duration::from_secs(1) {
            return Ok(());
        }
        self.checked = Instant::now();
        let current = self
            .devices
            .get_default_device(Direction::Render)
            .map_err(io::Error::other)?;
        if current.get_id().map_err(io::Error::other)? != self.id {
            return Err(io::Error::other("default audio endpoint changed"));
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

pub(super) fn capture(
    stop: Arc<AtomicBool>,
    packets: mpsc::Sender<Packet>,
    ready: oneshot::Sender<io::Result<()>>,
) -> io::Result<()> {
    let started = (|| {
        let com = Com::start()?;
        let endpoint = Endpoint::open(Direction::Capture)?;
        let capture = endpoint
            .client
            .get_audiocaptureclient()
            .map_err(io::Error::other)?;
        let mut encoder =
            rusty_opus::OpusEncoder::new(48_000, 2, rusty_opus::Application::RestrictedLowDelay)
                .map_err(io::Error::other)?;
        encoder.bitrate_bps = 96_000;
        endpoint.client.start_stream().map_err(io::Error::other)?;
        Ok::<_, io::Error>((com, endpoint, capture, encoder))
    })();
    let (_com, mut endpoint, capture, mut encoder) = match started {
        Ok(value) => value,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    // 分けて受け取ってから知らせる。ここで戻っても、COM は音声の部品より後に終わる。
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }
    let origin = Instant::now();
    let mut last_data = origin;
    let mut next_silence = origin + PERIOD;
    let mut seq = 0u32;
    let mut raw = Vec::new();
    let mut pcm = VecDeque::new();
    let mut samples = [0.0; SAMPLES];
    let mut compressed = [0; MAX_PAYLOAD];
    let mut send = |samples: &[f32], seq: &mut u32| -> io::Result<bool> {
        let len = encoder
            .encode(samples, FRAMES, &mut compressed)
            .map_err(io::Error::other)?;
        let packet = Packet {
            seq: *seq,
            capture_us: origin.elapsed().as_micros() as u64,
            bytes: compressed[..len].to_vec(),
        };
        *seq = seq.wrapping_add(1);
        match packets.try_send(packet) {
            // A full queue means the network stalled for 320 ms; this packet is lost.
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(true),
            Err(mpsc::error::TrySendError::Closed(_)) => Ok(false),
        }
    };
    while !stop.load(Ordering::Acquire) {
        endpoint.check_default()?;
        while let Some(count) = capture.get_next_packet_size().map_err(io::Error::other)? {
            if count == 0 {
                break;
            }
            raw.resize(count as usize * 8, 0);
            let (read, _) = capture
                .read_from_device(&mut raw)
                .map_err(io::Error::other)?;
            if read > 0 {
                last_data = Instant::now();
            }
            pcm.extend(
                raw[..read as usize * 8]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| {
                        let value = f32::from_le_bytes(*bytes);
                        if value.is_finite() {
                            value.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        }
                    }),
            );
            if pcm.len() > SAMPLES * 3 {
                pcm.drain(..pcm.len() - SAMPLES * 3);
            }
        }
        // The device clock paces the packets: encode only complete 20 ms frames, so
        // drift against the system clock never pads a frame with silence.
        while pcm.len() >= SAMPLES {
            for (sample, value) in samples.iter_mut().zip(pcm.drain(..SAMPLES)) {
                *sample = value;
            }
            if !send(&samples, &mut seq)? {
                return Ok(());
            }
        }
        // Loopback capture delivers nothing while no sound plays. Keep the stream
        // going with silence (and the tail of the last sound) on the system clock.
        let now = Instant::now();
        if now.duration_since(last_data) < PERIOD * 2 {
            // 無音と分かるまでの分も、後で続けて送って補う。
            next_silence = last_data + PERIOD;
        } else if now >= next_silence {
            next_silence += PERIOD;
            if now.duration_since(next_silence) > PERIOD * 5 {
                next_silence = now + PERIOD;
            }
            for sample in &mut samples {
                *sample = pcm.pop_front().unwrap_or(0.0);
            }
            if !send(&samples, &mut seq)? {
                return Ok(());
            }
        }
        thread::sleep(POLL);
    }
    Ok(())
}

pub(super) fn render(
    stop: Arc<AtomicBool>,
    queue: Queue,
    latency: &std::sync::atomic::AtomicU32,
) -> io::Result<()> {
    let _com = Com::start()?;
    let mut endpoint = Endpoint::open(Direction::Render)?;
    let render = endpoint
        .client
        .get_audiorenderclient()
        .map_err(io::Error::other)?;
    let capacity = endpoint
        .client
        .get_buffer_size()
        .map_err(io::Error::other)? as usize;
    endpoint.client.start_stream().map_err(io::Error::other)?;
    let mut samples = Vec::with_capacity(SAMPLES);
    let mut bytes = Vec::with_capacity(FRAMES * 8);
    while !stop.load(Ordering::Acquire) {
        endpoint.check_default()?;
        let available = endpoint
            .client
            .get_available_space_in_frames()
            .map_err(io::Error::other)? as usize;
        let queued = capacity.saturating_sub(available);
        let frames = available.min(FRAMES.saturating_sub(queued));
        if frames > 0 {
            samples.resize(frames * 2, 0.0);
            let buffered = {
                let mut queue = queue.lock().unwrap();
                queue.pull(&mut samples, Instant::now());
                queue.delay_ms()
            };
            // 再生デバイスに積んだ分 (48 kHz) も、これから鳴る遅れに含める。
            let device = ((queued + frames) * 1000 / 48_000) as u32;
            latency.store(buffered + device, Ordering::Relaxed);
            bytes.clear();
            for sample in &samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            render
                .write_to_device(&bytes, None)
                .map_err(io::Error::other)?;
        }
        thread::sleep(POLL);
    }
    Ok(())
}
