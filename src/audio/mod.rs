#[cfg(windows)]
mod media;
mod metadata;
mod sync;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use media::{MediaControls, run_user_worker as run_media_worker};
use metadata::Metadata;
pub use sync::{
    AutoDelay, Bluetooth, DELAY_CHOICES, DelayChoice, MAX_DELAY_MS, MediaGate, MediaStatus,
    VideoDelay,
};

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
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
/// How often audio that was never needed is cut by one frame.
const TRIM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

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

/// Frame tags of `ruvnc-audio/3`; older protocols send audio packets only.
const AUDIO_FRAME: u8 = 0;
const METADATA_FRAME: u8 = 1;

async fn send_packet(
    stream: &mut (impl AsyncWriteExt + Unpin),
    packet: &Packet,
    state: Option<[u8; 2]>,
    tagged: bool,
) -> io::Result<()> {
    let mut prefix = Vec::with_capacity(17);
    if tagged {
        prefix.push(AUDIO_FRAME);
    }
    if let Some(state) = state {
        prefix.extend_from_slice(&state);
    }
    prefix.extend_from_slice(&(packet.bytes.len() as u16).to_be_bytes());
    prefix.extend_from_slice(&packet.seq.to_be_bytes());
    prefix.extend_from_slice(&packet.capture_us.to_be_bytes());
    stream.write_all(&prefix).await?;
    stream.write_all(&packet.bytes).await?;
    stream.flush().await
}

async fn send_metadata(
    stream: &mut (impl AsyncWriteExt + Unpin),
    metadata: &Metadata,
) -> io::Result<()> {
    stream.write_u8(METADATA_FRAME).await?;
    stream.write_all(&metadata.encode()).await?;
    stream.flush().await
}

#[cfg_attr(not(windows), allow(dead_code))]
enum Frame {
    Audio(Packet, [u8; 2]),
    Metadata(Metadata),
}

#[cfg_attr(not(windows), allow(dead_code))]
async fn receive_frame(
    stream: &mut (impl AsyncReadExt + Unpin),
    controls: bool,
    tagged: bool,
) -> io::Result<Frame> {
    if tagged {
        match stream.read_u8().await? {
            AUDIO_FRAME => (),
            METADATA_FRAME => {
                let mut prefix = [0; 4];
                stream.read_exact(&mut prefix).await?;
                let mut body = vec![0; Metadata::body_len(prefix)?];
                stream.read_exact(&mut body).await?;
                return Metadata::decode(&body).map(Frame::Metadata);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid audio frame",
                ));
            }
        }
    }
    let (packet, state) = receive_packet(stream, controls).await?;
    Ok(Frame::Audio(packet, state))
}

async fn receive_packet(
    stream: &mut (impl AsyncReadExt + Unpin),
    controls: bool,
) -> io::Result<(Packet, [u8; 2])> {
    let mut state = [0; 2];
    if controls {
        stream.read_exact(&mut state).await?;
    }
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
    Ok((
        Packet {
            seq: u32::from_be_bytes(header[2..6].try_into().unwrap()),
            capture_us: u64::from_be_bytes(header[6..].try_into().unwrap()),
            bytes,
        },
        state,
    ))
}

pub(crate) async fn transmit(
    stream: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    mut closed: watch::Receiver<bool>,
    controls: bool,
    metadata: bool,
    controls_as_user: bool,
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
    #[cfg(windows)]
    let media = controls
        .then(|| match media::server(stop.0.clone(), controls_as_user) {
            Ok(worker) => Some(worker),
            Err(error) => {
                crate::log_error!("Remote media controls: {error}");
                None
            }
        })
        .flatten();
    #[cfg(not(windows))]
    let _ = (controls, controls_as_user);
    #[cfg(windows)]
    let mut track = media
        .as_ref()
        .filter(|_| metadata)
        .map(|(_, _, track)| track.clone());
    let (mut reader, mut writer) = tokio::io::split(stream);
    let commands = async {
        #[cfg(windows)]
        if let Some((commands, _, _)) = &media {
            loop {
                let byte = reader.read_u8().await?;
                if let Some(command) = media::Command::from_wire(byte) {
                    let _ = commands.try_send(command);
                }
            }
        }
        let _ = &mut reader;
        std::future::pending::<io::Result<()>>().await
    };
    let packets = async {
        while let Some(packet) = receiver.recv().await {
            #[cfg(windows)]
            if let Some(track) = &mut track
                && track.has_changed().unwrap_or(false)
            {
                let current = track.borrow_and_update().clone();
                tokio::time::timeout(TIMEOUT, send_metadata(&mut writer, &current)).await??;
            }
            #[cfg(windows)]
            let state = controls.then(|| {
                media
                    .as_ref()
                    .map_or(media::CLOSED, |(_, state, _)| *state.borrow())
            });
            #[cfg(not(windows))]
            let state = None;
            tokio::time::timeout(TIMEOUT, send_packet(&mut writer, &packet, state, metadata))
                .await??;
        }
        Ok(())
    };
    tokio::select! {
        _ = closed.wait_for(|value| *value) => Ok(()),
        result = commands => result,
        result = packets => result,
    }
}

pub struct Playback {
    shutdown: watch::Sender<bool>,
    /// 受け取った音声が鳴るまでの遅れ (ms)。鳴らしていなければ 0。
    latency: Arc<AtomicU32>,
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(windows)]
    media: watch::Receiver<Option<media::RemoteSession>>,
    /// 接続先が再生状態を送ってくる接続か。
    #[cfg(windows)]
    media_reported: Arc<AtomicBool>,
}

impl Playback {
    pub fn start(peer: AudioPeer, controls: bool) -> io::Result<Self> {
        let (shutdown, mut stop) = watch::channel(false);
        #[cfg(windows)]
        let (publish_media, media) = watch::channel(None);
        let latency = Arc::new(AtomicU32::new(0));
        let measured = latency.clone();
        #[cfg(windows)]
        let media_reported = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let reporting = media_reported.clone();
        let worker = std::thread::Builder::new().name("ruvnc-play-audio".into()).spawn(move || {
            match crate::session::runtime() {
                Ok(runtime) => runtime.block_on(async {
                    loop {
                        tokio::select! {
                            _ = stop.wait_for(|value| *value) => break,
                            result = receive(&peer, controls, &measured, #[cfg(windows)] (&publish_media, &reporting)) => if let Err(error) = result { crate::log_error!("Audio playback: {error}"); },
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
            latency,
            worker: Some(worker),
            #[cfg(windows)]
            media,
            #[cfg(windows)]
            media_reported,
        })
    }

    /// 接続先のメディアの再生状態。
    pub fn media_status(&self) -> MediaStatus {
        #[cfg(windows)]
        {
            if self.media_reported.load(Ordering::Relaxed) {
                let state = self
                    .media
                    .borrow()
                    .as_ref()
                    .map_or(media::CLOSED, |session| session.state);
                return media::status(state);
            }
        }
        MediaStatus::Unknown
    }

    /// 受け取った音声が鳴るまでの遅れ (ms)。ジッターバッファと再生デバイスにためた量。
    pub fn latency_ms(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    pub fn attach_media_controls(
        &self,
        hwnd: ::windows::Win32::Foundation::HWND,
    ) -> ::windows::core::Result<MediaControls> {
        MediaControls::attach(hwnd, self.media.clone())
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

async fn receive(
    peer: &AudioPeer,
    controls: bool,
    latency: &Arc<AtomicU32>,
    #[cfg(windows)] (media_state, media_reported): (
        &watch::Sender<Option<media::RemoteSession>>,
        &AtomicBool,
    ),
) -> io::Result<()> {
    let (mut stream, controls, tagged) = peer.connect(cfg!(windows) && controls).await?;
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
        struct ClearMedia<'a>(
            &'a watch::Sender<Option<media::RemoteSession>>,
            &'a AtomicBool,
        );
        impl Drop for ClearMedia<'_> {
            fn drop(&mut self) {
                self.1.store(false, Ordering::Relaxed);
                self.0.send_replace(None);
            }
        }
        let _clear_media = ClearMedia(media_state, media_reported);
        media_reported.store(controls, Ordering::Relaxed);
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (commands, mut pending) = tokio::sync::mpsc::channel::<media::Command>(8);
        let send_controls = async {
            while let Some(command) = pending.recv().await {
                tokio::time::timeout(TIMEOUT, async {
                    writer.write_u8(command as u8).await?;
                    writer.flush().await
                })
                .await??;
            }
            Ok::<(), io::Error>(())
        };
        tokio::pin!(send_controls);
        let stop = Stop(Arc::new(AtomicBool::new(false)));
        let flag = stop.0.clone();
        let queue = Arc::new(std::sync::Mutex::new(JitterBuffer::new(
            std::time::Instant::now(),
        )));
        let render_queue = queue.clone();
        let render_latency = latency.clone();
        let (done, mut finished) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("ruvnc-render-audio".into())
            .spawn(move || {
                let result = windows::render(flag, render_queue, &render_latency);
                render_latency.store(0, Ordering::Relaxed);
                let _ = done.send(result);
            })?;
        let mut decoder = rusty_opus::OpusDecoder::new(48_000, 2).map_err(io::Error::other)?;
        let mut samples = [0.0; SAMPLES];
        let mut expected = None::<u32>;
        let mut losses = Losses::default();
        let mut last_state = media::CLOSED;
        let mut track = Arc::new(Metadata::default());
        loop {
            let frame = tokio::select! {
                result = &mut send_controls, if controls => return result,
                result = &mut finished => return result.map_err(io::Error::other)?,
                frame = tokio::time::timeout(TIMEOUT, receive_frame(&mut reader, controls, tagged)) => frame??,
            };
            let (next, state) = match frame {
                Frame::Audio(packet, state) => (packet, state),
                Frame::Metadata(metadata) => {
                    track = Arc::new(metadata);
                    media_state.send_replace(Some(media::RemoteSession {
                        state: last_state,
                        commands: commands.clone(),
                        track: track.clone(),
                    }));
                    continue;
                }
            };
            if state != last_state {
                media_state.send_replace(Some(media::RemoteSession {
                    state,
                    commands: commands.clone(),
                    track: track.clone(),
                }));
                last_state = state;
            }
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
    {
        let _ = (controls, tagged, latency);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WASAPI requires Windows",
        ))
    }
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
    /// 再生中に残っていた量の最小値と、測り始めた時刻。
    lowest: usize,
    lowest_since: std::time::Instant,
}

impl JitterBuffer {
    pub(crate) fn new(now: std::time::Instant) -> Self {
        Self {
            samples: std::collections::VecDeque::new(),
            target: START_TARGET,
            playing: false,
            calm_since: now,
            lowest: usize::MAX,
            lowest_since: now,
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

    /// Audio waiting here, in milliseconds. While buffering, the amount playback waits for.
    pub(crate) fn delay_ms(&self) -> u32 {
        let samples = if self.playing {
            self.samples.len()
        } else {
            self.target * SAMPLES
        };
        (samples / (SAMPLES / 20)) as u32
    }

    /// Fills `out` with interleaved samples, or silence while buffering.
    pub(crate) fn pull(&mut self, out: &mut [f32], now: std::time::Instant) {
        if !self.playing {
            if self.samples.len() < self.target * SAMPLES {
                out.fill(0.0);
                return;
            }
            self.playing = true;
            self.lowest = usize::MAX;
            self.lowest_since = now;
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
        if self.playing {
            self.trim(now);
        }
    }

    /// 回線が詰まった後にまとめて届いた分は、放っておくと遅れとして残り続ける。
    /// しばらく一度も使わなかった余りを、20 ms ずつ捨てる。
    fn trim(&mut self, now: std::time::Instant) {
        self.lowest = self.lowest.min(self.samples.len());
        if now.duration_since(self.lowest_since) < TRIM_INTERVAL {
            return;
        }
        if self.lowest >= (self.target + 1) * SAMPLES {
            self.samples.drain(..SAMPLES);
        }
        self.lowest = usize::MAX;
        self.lowest_since = now;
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

    #[tokio::test]
    async fn audio_packets_keep_legacy_framing_without_media_controls() -> io::Result<()> {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let packet = Packet {
            seq: 7,
            capture_us: 9,
            bytes: vec![0xa1, 0xb2],
        };
        let legacy = [0, 2, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 9, 0xa1, 0xb2];
        for state in [None, Some([3, 0b11010])] {
            send_packet(&mut writer, &packet, state, false).await?;
            if let Some(expected) = state {
                let mut prefix = [0; 2];
                reader.read_exact(&mut prefix).await?;
                assert_eq!(prefix, expected);
            }
            let mut bytes = [0; 16];
            reader.read_exact(&mut bytes).await?;
            assert_eq!(bytes, legacy);
            send_packet(&mut writer, &packet, state, false).await?;
            let (received, received_state) = receive_packet(&mut reader, state.is_some()).await?;
            assert_eq!(received_state, state.unwrap_or_default());
            assert_eq!(received.seq, packet.seq);
            assert_eq!(received.capture_us, packet.capture_us);
            assert_eq!(received.bytes, packet.bytes);
        }
        Ok(())
    }

    #[tokio::test]
    async fn tagged_frames_carry_track_information_between_packets() -> io::Result<()> {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let packet = Packet {
            seq: 7,
            capture_us: 9,
            bytes: vec![0xa1, 0xb2],
        };
        let track = Metadata::new("曲名", "歌手", vec![1, 2, 3]);
        let sender = async {
            send_packet(&mut writer, &packet, Some([3, 1]), true).await?;
            send_metadata(&mut writer, &track).await?;
            send_packet(&mut writer, &packet, Some([4, 2]), true).await?;
            writer.write_u8(9).await
        };
        let receiver = async {
            let mut frames = Vec::new();
            for _ in 0..3 {
                frames.push(receive_frame(&mut reader, true, true).await?);
            }
            let invalid = receive_frame(&mut reader, true, true).await;
            Ok::<_, io::Error>((frames, invalid))
        };
        let (sent, received) = tokio::join!(sender, receiver);
        sent?;
        let (frames, invalid) = received?;
        assert!(matches!(&frames[0], Frame::Audio(p, [3, 1]) if p.bytes == packet.bytes));
        assert!(matches!(&frames[1], Frame::Metadata(m) if *m == track));
        assert!(matches!(&frames[2], Frame::Audio(p, [4, 2]) if p.seq == 7));
        assert_eq!(
            invalid.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }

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
    fn the_delay_left_by_a_burst_is_worked_off() {
        let mut now = Instant::now();
        let mut buffer = JitterBuffer::new(now);
        for _ in 0..START_TARGET + HEADROOM {
            buffer.push(&[0.1; SAMPLES]);
        }
        let mut out = [0.0; SAMPLES];
        buffer.pull(&mut out, now);
        let burst = buffer.delay_ms();
        // 1 分間、20 ms ごとに 1 個ずつ届いて鳴る。
        for _ in 0..3000 {
            now += Duration::from_millis(20);
            buffer.push(&[0.1; SAMPLES]);
            buffer.pull(&mut out, now);
        }
        assert!(burst >= 240);
        assert!(buffer.playing);
        assert!(buffer.delay_ms() <= START_TARGET as u32 * 20 + 20);
    }

    #[test]
    fn delay_reports_the_target_while_buffering_then_what_is_queued() {
        let start = Instant::now();
        let mut buffer = JitterBuffer::new(start);
        assert_eq!(buffer.delay_ms(), 100);
        for _ in 0..6 {
            buffer.push(&[0.1; SAMPLES]);
        }
        let mut out = [0.0; SAMPLES];
        buffer.pull(&mut out, start);
        assert_eq!(buffer.delay_ms(), 100);
        buffer.pull(&mut out, start);
        assert_eq!(buffer.delay_ms(), 80);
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
