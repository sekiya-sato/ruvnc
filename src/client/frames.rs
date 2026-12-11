use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[cfg(windows)]
use ruvnc::platform::windows::video::{GpuFrame, ScreenDecoder};
use ruvnc::rfb::Client;
#[cfg(windows)]
use ruvnc::rfb::CursorShape;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Frame {
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) pixels: Arc<Vec<u32>>,
    #[cfg(windows)]
    pub(super) cursor: Option<Arc<CursorShape>>,
    #[cfg(windows)]
    pub(super) video: Option<GpuFrame>,
    pub(super) sequence: u64,
    #[cfg(windows)]
    pub(super) virtual_desktops: Option<Arc<ruvnc::rfb::VirtualDesktops>>,
    pub(super) encodings: [u64; 6],
    #[cfg(windows)]
    pub(super) encoding: &'static str,
    #[cfg(windows)]
    pub(super) link_kbps: Option<f64>,
    #[cfg(windows)]
    pub(super) paced_rate: Option<f64>,
    #[cfg(windows)]
    pub(super) quality: Option<u8>,
}

impl Frame {
    /// The client's state after an update, with its pixels already copied out.
    pub(super) fn snapshot(client: &Client, pixels: Vec<u32>, sequence: u64) -> Self {
        Self {
            width: client.width,
            height: client.height,
            pixels: Arc::new(pixels),
            #[cfg(windows)]
            cursor: client.cursor(),
            #[cfg(windows)]
            video: None,
            sequence,
            #[cfg(windows)]
            virtual_desktops: client.virtual_desktops(),
            encodings: client.encoding_counts(),
            #[cfg(windows)]
            encoding: client.image_encoding(),
            #[cfg(windows)]
            link_kbps: client.link_kbps(),
            #[cfg(windows)]
            paced_rate: client.paced_rate(),
            #[cfg(windows)]
            quality: client.quality(),
        }
    }
}

pub(super) struct FrameStream {
    pending: Arc<Mutex<Option<io::Result<Frame>>>>,
    socket: TcpStream,
    worker: Option<JoinHandle<()>>,
    #[cfg(windows)]
    gpu_fallback: Arc<AtomicBool>,
}

impl FrameStream {
    pub(super) fn start(mut client: Client) -> io::Result<Self> {
        // Decoding always advances to preserve CopyRect and zlib state. Only presentation can
        // skip superseded frames. Keeping a single slot avoids blocking the network on the UI.
        let pending = Arc::new(Mutex::new(None::<io::Result<Frame>>));
        let producer = pending.clone();
        let socket = client.socket().try_clone()?;
        #[cfg(windows)]
        let gpu_fallback = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let fallback = gpu_fallback.clone();
        let worker = std::thread::Builder::new()
            .name("ruvnc-frame-reader".into())
            .spawn(move || {
                #[cfg(not(windows))]
                let mut sequence = 0_u64;
                #[cfg(windows)]
                let result = read_windows_frames(&mut client, &producer, &fallback);
                #[cfg(windows)]
                if let Err(error) = result {
                    *producer.lock().unwrap() = Some(Err(error));
                }
                #[cfg(not(windows))]
                loop {
                    match client.update(true) {
                        Ok(image) => {
                            sequence += 1;
                            let mut next = producer.lock().unwrap();
                            let mut pixels = next
                                .take()
                                .and_then(Result::ok)
                                .and_then(|frame| Arc::try_unwrap(frame.pixels).ok())
                                .unwrap_or_default();
                            pixels.clear();
                            pixels.extend_from_slice(image);
                            *next = Some(Ok(Frame::snapshot(&client, pixels, sequence)));
                        }
                        Err(error) => {
                            *producer.lock().unwrap() = Some(Err(error));
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            pending,
            socket,
            worker: Some(worker),
            #[cfg(windows)]
            gpu_fallback,
        })
    }

    pub(super) fn next(&self) -> Option<io::Result<Frame>> {
        self.pending.lock().unwrap().take()
    }

    #[cfg(windows)]
    pub(super) fn request_gpu_fallback(&self) {
        self.gpu_fallback.store(true, Ordering::Release);
    }
}

#[cfg(windows)]
fn read_windows_frames(
    client: &mut Client,
    producer: &Mutex<Option<io::Result<Frame>>>,
    fallback: &AtomicBool,
) -> io::Result<()> {
    let mut decoder = if client.gpu_requested() {
        match ScreenDecoder::open() {
            Ok(decoder) => {
                client.enable_gpu()?;
                Some(decoder)
            }
            Err(error) => {
                ruvnc::log_error!("GPU video unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    let mut frame = None::<GpuFrame>;
    let mut sequence = 0;
    loop {
        if fallback.swap(false, Ordering::AcqRel) && decoder.take().is_some() {
            client.disable_gpu()?;
        }
        client.update(true)?;
        if let Some(unit) = client.take_video() {
            let Some(decoder_ref) = decoder.as_mut() else {
                continue;
            };
            match decoder_ref.decode(client.width, client.height, unit.reset, &unit.bytes) {
                Ok(Some(decoded)) => frame = Some(decoded),
                Ok(None) => continue,
                Err(error) => {
                    ruvnc::log_error!("GPU video decode fallback: {error}");
                    decoder = None;
                    client.disable_gpu()?;
                    continue;
                }
            }
        } else if client.image_encoding() != "H.264 GPU" {
            frame = None;
        }
        sequence += 1;
        let mut next = producer.lock().unwrap();
        let mut pixels = next
            .take()
            .and_then(Result::ok)
            .and_then(|frame| Arc::try_unwrap(frame.pixels).ok())
            .unwrap_or_default();
        pixels.clear();
        if frame.is_none() {
            pixels.extend_from_slice(client.pixels());
        }
        let mut update = Frame::snapshot(client, pixels, sequence);
        update.video = frame.clone();
        *next = Some(Ok(update));
    }
}

impl Drop for FrameStream {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
