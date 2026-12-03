use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use ruvnc::rfb::Client;
#[cfg(windows)]
use ruvnc::rfb::CursorShape;

pub(super) struct Frame {
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) pixels: Arc<Vec<u32>>,
    #[cfg(windows)]
    pub(super) cursor: Option<Arc<CursorShape>>,
    pub(super) sequence: u64,
    pub(super) encodings: [u64; 6],
    #[cfg(windows)]
    pub(super) encoding: &'static str,
    #[cfg(windows)]
    pub(super) link_kbps: Option<f64>,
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
            sequence,
            encodings: client.encoding_counts(),
            #[cfg(windows)]
            encoding: client.image_encoding(),
            #[cfg(windows)]
            link_kbps: client.link_kbps(),
            #[cfg(windows)]
            quality: client.quality(),
        }
    }
}

pub(super) struct FrameStream {
    pending: Arc<Mutex<Option<io::Result<Frame>>>>,
    socket: TcpStream,
    worker: Option<JoinHandle<()>>,
}

impl FrameStream {
    pub(super) fn start(mut client: Client) -> io::Result<Self> {
        // Decoding always advances to preserve CopyRect and zlib state. Only presentation can
        // skip superseded frames. Keeping a single slot avoids blocking the network on the UI.
        let pending = Arc::new(Mutex::new(None::<io::Result<Frame>>));
        let producer = pending.clone();
        let socket = client.socket().try_clone()?;
        let worker = std::thread::Builder::new()
            .name("ruvnc-frame-reader".into())
            .spawn(move || {
                let mut sequence = 0_u64;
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
        })
    }

    pub(super) fn next(&self) -> Option<io::Result<Frame>> {
        self.pending.lock().unwrap().take()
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
