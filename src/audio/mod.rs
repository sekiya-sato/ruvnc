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
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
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
                queue.lock().unwrap().clear();
                decoder = rusty_opus::OpusDecoder::new(48_000, 2).map_err(io::Error::other)?;
            } else {
                for _ in 0..gap {
                    decode(&mut decoder, &[], &mut samples)?;
                    windows::enqueue(&queue, &samples);
                }
            }
            decode(&mut decoder, &next.bytes, &mut samples)?;
            windows::enqueue(&queue, &samples);
            expected = Some(next.seq.wrapping_add(1));
        }
    }
    #[cfg(not(windows))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "WASAPI requires Windows",
    ))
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
