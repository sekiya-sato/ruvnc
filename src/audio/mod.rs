#[cfg(windows)]
mod windows;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};

use crate::session::{AudioPeer, TIMEOUT};

const FRAMES: usize = 960;
const SAMPLES: usize = FRAMES * 2;
const MAX_PAYLOAD: usize = 1275;
/// Encoded 20 ms packets waiting for the network: absorbs a stalled TLS writer for
/// 320 ms instead of dropping packets as soon as one send is late.
const SEND_QUEUE: usize = 16;
/// Playback starts once this many 20 ms frames are buffered (100 ms).
const START_TARGET: usize = 5;
/// A LAN rarely needs less than 80 ms; the Internet may need up to 400 ms.
const MIN_TARGET: usize = 4;
const MAX_TARGET: usize = 20;
/// Each underrun buffers 40 ms more before playing again.
const TARGET_STEP: usize = 2;
/// Frames kept above the target, so a burst after a TCP stall is played rather than cut.
const HEADROOM: usize = 8;
/// After this long without an underrun, the target shrinks by one frame.
const CALM: std::time::Duration = std::time::Duration::from_secs(30);

struct Packet {
    seq: u32,
    capture_us: u64,
    bytes: Vec<u8>,
}

struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

async fn send_packet(stream: &mut (impl AsyncWriteExt + Unpin), packet: &Packet) -> io::Result<()> {
    let mut header = [0u8; 14];
    header[..2].copy_from_slice(&(packet.bytes.len() as u16).to_be_bytes());
    header[2..6].copy_from_slice(&packet.seq.to_be_bytes());
    header[6..].copy_from_slice(&packet.capture_us.to_be_bytes());
    stream.write_all(&header).await?;
    stream.write_all(&packet.bytes).await?;
    stream.flush().await
}

async fn receive_packet(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<Packet> {
    let mut header = [0u8; 14];
    stream.read_exact(&mut header).await?;
    let len = usize::from(u16::from_be_bytes(header[..2].try_into().unwrap()));
    if !(1..=MAX_PAYLOAD).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid audio payload size",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(Packet {
        seq: u32::from_be_bytes(header[2..6].try_into().unwrap()),
        capture_us: u64::from_be_bytes(header[6..].try_into().unwrap()),
        bytes,
    })
}

pub(crate) async fn transmit(
    stream: &mut (impl AsyncWriteExt + Unpin),
    mut closed: watch::Receiver<bool>,
) -> io::Result<()> {
    let stop = Stop(Arc::new(AtomicBool::new(false)));
    let (packets, mut receiver) = tokio::sync::mpsc::channel::<Packet>(SEND_QUEUE);
    let (ready, started) = tokio::sync::oneshot::channel();
    let flag = stop.0.clone();
    std::thread::Builder::new()
        .name("ruvnc-capture-audio".into())
        .spawn(move || {
            #[cfg(windows)]
            let result = windows::capture(flag, packets, ready);
            #[cfg(not(windows))]
            let result = {
                let _ = (flag, packets);
                let _ = ready.send(Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "WASAPI requires Windows",
                )));
                Ok::<(), io::Error>(())
            };
            if let Err(error) = result {
                crate::log_error!("Audio capture: {error}");
            }
        })?;
    let initialized = tokio::select! {
        result = tokio::time::timeout(TIMEOUT, started) => result?.map_err(io::Error::other)?,
        _ = closed.wait_for(|value| *value) => return Ok(()),
    };
    stream.write_u8(u8::from(initialized.is_err())).await?;
    stream.flush().await?;
    initialized?;
    loop {
        let packet = tokio::select! {
            _ = closed.wait_for(|value| *value) => return Ok(()),
            packet = receiver.recv() => match packet {
                Some(packet) => packet,
                None => return Ok(()), // The capture thread stopped and logged why.
            },
        };
        tokio::select! {
            _ = closed.wait_for(|value| *value) => return Ok(()),
            sent = tokio::time::timeout(TIMEOUT, send_packet(stream, &packet)) => sent??,
        }
    }
}

pub struct Playback {
    shutdown: watch::Sender<bool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Playback {
    pub fn start(peer: AudioPeer) -> io::Result<Self> {
        let (shutdown, mut stop) = watch::channel(false);
        let worker = std::thread::Builder::new().name("ruvnc-play-audio".into()).spawn(move || {
            match crate::session::runtime() {
                Ok(runtime) => runtime.block_on(async {
                    loop {
                        tokio::select! {
                            _ = stop.wait_for(|value| *value) => break,
                            result = receive(&peer) => if let Err(error) = result { crate::log_error!("Audio playback: {error}"); },
                        }
                        tokio::select! {
                            _ = stop.wait_for(|value| *value) => break,
                            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => (),
                        }
                    }
                }),
                Err(error) => crate::log_error!("Audio playback: {error}"),
            }
        })?;
        Ok(Self {
            shutdown,
            worker: Some(worker),
        })
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn receive(peer: &AudioPeer) -> io::Result<()> {
    let mut stream = peer.connect().await?;
    tokio::time::timeout(TIMEOUT, async {
        stream.write_all(&peer.ticket).await?;
        stream.flush().await?;
        if stream.read_u8().await? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "server refused audio",
            ));
        }
        Ok::<(), io::Error>(())
    })
    .await??;
    #[cfg(windows)]
    {
        let stop = Stop(Arc::new(AtomicBool::new(false)));
        let flag = stop.0.clone();
        let queue = Arc::new(std::sync::Mutex::new(JitterBuffer::new(
            std::time::Instant::now(),
        )));
        let render_queue = queue.clone();
        let (done, mut finished) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("ruvnc-render-audio".into())
            .spawn(move || {
                let _ = done.send(windows::render(flag, render_queue));
            })?;
        let mut decoder = rusty_opus::OpusDecoder::new(48_000, 2).map_err(io::Error::other)?;
        let mut samples = [0.0; SAMPLES];
        let mut expected = None::<u32>;
        let mut losses = Losses::default();
        loop {
            let next = tokio::select! {
                result = &mut finished => return result.map_err(io::Error::other)?,
                packet = tokio::time::timeout(TIMEOUT, receive_packet(&mut stream)) => packet??,
            };
            let gap = expected.map_or(0, |value| next.seq.wrapping_sub(value));
            losses.record(gap);
            if gap > 3 {
                queue.lock().unwrap().reset();
                decoder = rusty_opus::OpusDecoder::new(48_000, 2).map_err(io::Error::other)?;
            } else {
                for _ in 0..gap {
                    decode(&mut decoder, &[], &mut samples)?;
                    queue.lock().unwrap().push(&samples);
                }
            }
            decode(&mut decoder, &next.bytes, &mut samples)?;
            queue.lock().unwrap().push(&samples);
            expected = Some(next.seq.wrapping_add(1));
        }
    }
    #[cfg(not(windows))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "WASAPI requires Windows",
    ))
}

/// Decoded samples waiting for the audio device. Packets cross the Internet with uneven
/// delays, and a screen update can hold the link for a moment. Each underrun raises the
/// amount buffered before playback resumes; a calm period lowers it again, so a LAN
/// keeps a short delay while a jittery link stops dropping out.
pub(crate) struct JitterBuffer {
    samples: std::collections::VecDeque<f32>,
    /// Frames of 20 ms to collect before playing.
    target: usize,
    playing: bool,
    calm_since: std::time::Instant,
}

impl JitterBuffer {
    pub(crate) fn new(now: std::time::Instant) -> Self {
        Self {
            samples: std::collections::VecDeque::new(),
            target: START_TARGET,
            playing: false,
            calm_since: now,
        }
    }

    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.samples.extend(samples);
        let limit = (self.target + HEADROOM) * SAMPLES;
        let excess = self.samples.len().saturating_sub(limit);
        self.samples.drain(..excess);
    }

    /// Drops buffered audio after a long gap in the stream.
    pub(crate) fn reset(&mut self) {
        self.samples.clear();
        self.playing = false;
    }

    /// Fills `out` with interleaved samples, or silence while buffering.
    pub(crate) fn pull(&mut self, out: &mut [f32], now: std::time::Instant) {
        if !self.playing {
            if self.samples.len() < self.target * SAMPLES {
                out.fill(0.0);
                return;
            }
            self.playing = true;
        }
        let available = self.samples.len().min(out.len());
        for (slot, sample) in out.iter_mut().zip(self.samples.drain(..available)) {
            *slot = sample;
        }
        if available < out.len() {
            // Play what arrived, then buffer more before resuming.
            out[available..].fill(0.0);
            self.playing = false;
            let previous = self.target;
            self.target = (self.target + TARGET_STEP).min(MAX_TARGET);
            self.calm_since = now;
            if self.target != previous {
                crate::log_info!(
                    "Audio: buffer ran dry; now buffering {} ms",
                    self.target * 20
                );
            }
        } else if now.duration_since(self.calm_since) >= CALM {
            self.calm_since = now;
            if self.target > MIN_TARGET {
                self.target -= 1;
            }
        }
    }

    #[cfg(test)]
    fn target(&self) -> usize {
        self.target
    }
}

/// Missing packets seen by the viewer, logged at most once a minute so that audio
/// dropouts can be told apart from causes outside ruVNC.
#[cfg(windows)]
struct Losses {
    concealed: u32,
    resets: u32,
    since: std::time::Instant,
}

#[cfg(windows)]
impl Default for Losses {
    fn default() -> Self {
        Self {
            concealed: 0,
            resets: 0,
            since: std::time::Instant::now(),
        }
    }
}

#[cfg(windows)]
impl Losses {
    fn record(&mut self, gap: u32) {
        match gap {
            0 => (),
            1..=3 => self.concealed += gap,
            _ => self.resets += 1,
        }
        if self.since.elapsed() >= std::time::Duration::from_secs(60) {
            if self.concealed != 0 || self.resets != 0 {
                crate::log_info!(
                    "Audio: {} lost packets concealed, {} longer gaps restarted playback in the last {} s",
                    self.concealed,
                    self.resets,
                    self.since.elapsed().as_secs()
                );
            }
            *self = Self::default();
        }
    }
}

#[cfg(windows)]
fn decode(
    decoder: &mut rusty_opus::OpusDecoder,
    bytes: &[u8],
    samples: &mut [f32],
) -> io::Result<()> {
    if decoder
        .decode(bytes, FRAMES, samples)
        .map_err(io::Error::other)?
        != FRAMES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected 20 ms of audio",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn jitter_buffer_waits_for_the_target_then_plays_in_order() {
        let start = Instant::now();
        let mut buffer = JitterBuffer::new(start);
        let mut out = [1.0; 4];
        for frame in 0..START_TARGET - 1 {
            buffer.push(&[frame as f32 + 1.0; SAMPLES]);
        }
        buffer.pull(&mut out, start);
        assert_eq!(out, [0.0; 4], "silence until the target is buffered");
        buffer.push(&[9.0; SAMPLES]);
        buffer.pull(&mut out, start);
        assert_eq!(out, [1.0; 4], "the first buffered frame plays first");
    }

    #[test]
    fn underruns_grow_the_buffer_and_calm_shrinks_it() {
        let start = Instant::now();
        let mut buffer = JitterBuffer::new(start);
        for _ in 0..START_TARGET {
            buffer.push(&[0.5; SAMPLES]);
        }
        let mut out = vec![0.0; SAMPLES * START_TARGET + 2];
        buffer.pull(&mut out, start);
        assert_eq!(out[SAMPLES * START_TARGET - 1], 0.5);
        assert_eq!(
            out[SAMPLES * START_TARGET],
            0.0,
            "padding after the last sample"
        );
        assert_eq!(buffer.target(), START_TARGET + TARGET_STEP);

        for _ in 0..buffer.target() {
            buffer.push(&[0.5; SAMPLES]);
        }
        let mut out = [0.0; 2];
        buffer.pull(&mut out, start + CALM);
        assert_eq!(buffer.target(), START_TARGET + TARGET_STEP - 1);
        buffer.pull(&mut out, start + CALM + Duration::from_secs(1));
        assert_eq!(buffer.target(), START_TARGET + TARGET_STEP - 1);
    }

    #[test]
    fn a_burst_after_a_stall_keeps_only_the_headroom() {
        let mut buffer = JitterBuffer::new(Instant::now());
        for _ in 0..START_TARGET + HEADROOM + 5 {
            buffer.push(&[0.0; SAMPLES]);
        }
        assert_eq!(buffer.samples.len(), (START_TARGET + HEADROOM) * SAMPLES);
    }

    #[test]
    fn the_target_stays_within_bounds() {
        let start = Instant::now();
        let mut buffer = JitterBuffer::new(start);
        for _ in 0..20 {
            for _ in 0..buffer.target() {
                buffer.push(&[0.0; SAMPLES]);
            }
            buffer.pull(&mut vec![0.0; SAMPLES * MAX_TARGET * 2], start);
        }
        assert_eq!(buffer.target(), MAX_TARGET);
        let mut out = [0.0; 2];
        let mut now = start;
        for _ in 0..40 {
            now += CALM;
            buffer.push(&[0.0; 2]);
            buffer.playing = true;
            buffer.pull(&mut out, now);
        }
        assert_eq!(buffer.target(), MIN_TARGET);
    }
}
